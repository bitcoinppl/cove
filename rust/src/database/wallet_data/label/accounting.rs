//! Optional transaction facts live apart from editable label text

use std::collections::BTreeMap;

use bip329::{Label, Labels, ParsedLabels, TransactionRecord, error::ParseError};
use bitcoin::Txid;
use redb::{ReadableTable as _, WriteTransaction};
use serde::{Deserialize, Serialize};

use super::{Error, LabelsTable};
use crate::{database::wallet_data::PayjoinAmounts, transaction::TxId};

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize, Serialize)]
pub(crate) struct Accounting {
    #[serde(skip_serializing_if = "Option::is_none")]
    protocol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fee_share: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fee: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LabelBackup {
    pub(crate) labels: Labels,
    pub(crate) transactions: BTreeMap<Txid, Accounting>,
}

impl From<ParsedLabels> for LabelBackup {
    fn from(parsed: ParsedLabels) -> Self {
        Self { labels: parsed.labels, transactions: BTreeMap::new() }
    }
}

impl LabelBackup {
    pub(crate) fn parse(jsonl: &str) -> Result<Self, ParseError> {
        use serde::de::Error as _;

        let mut backup = Self::from(Labels::try_from_str_with_metadata(jsonl)?);
        for (line, label) in jsonl.trim().lines().zip(backup.labels.iter()) {
            let Label::Transaction(tx) = label else { continue };
            let facts: Accounting = serde_json::from_str(line)?;
            if facts == Accounting::default() {
                continue;
            }

            let max = bitcoin::Amount::MAX_MONEY.to_sat();
            if facts.protocol.as_ref().is_some_and(|name| name.trim().is_empty())
                || facts.fee.is_some_and(|fee| fee > max)
                || facts.value.is_some_and(|value| value.unsigned_abs() > max)
                || facts.fee_share.is_some_and(|share| share > facts.fee.unwrap_or(max))
            {
                return Err(serde_json::Error::custom("invalid transaction accounting").into());
            }

            backup.transactions.insert(tx.ref_, facts);
        }

        Ok(backup)
    }
}

#[derive(Serialize)]
struct TransactionLine {
    #[serde(flatten)]
    label: Label,
    #[serde(flatten)]
    accounting: Accounting,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WalletFee {
    Verified(PayjoinAmounts),
    Network,
    UnknownShare,
    Share(bitcoin::Amount),
}

impl LabelsTable {
    pub(crate) fn wallet_fee(&self, id: Txid) -> Result<WalletFee, Error> {
        let table = self.read_table(super::ACCOUNTING_TABLE)?;
        let facts = table.get(TxId::from(id))?.map(|row| row.value()).unwrap_or_default();

        Ok(match facts.fee_share {
            Some(share) => WalletFee::Share(bitcoin::Amount::from_sat(share)),
            // only wallet ownership of every input can establish that it paid the entire fee
            None => WalletFee::UnknownShare,
        })
    }

    pub(crate) fn export_jsonl(&self) -> Result<String, Error> {
        let labels = self.all_labels()?;
        let table = self.read_table(super::ACCOUNTING_TABLE)?;
        let mut transactions = BTreeMap::new();
        for row in table.iter()? {
            let (key, facts) = row?;
            transactions.insert(key.value().0, facts.value());
        }

        let mut lines = Vec::new();
        for label in labels.into_vec() {
            let facts = match &label {
                Label::Transaction(tx) => transactions.remove(&tx.ref_),
                _ => None,
            };
            let line = match facts {
                Some(accounting) => serde_json::to_string(&TransactionLine { label, accounting }),
                None => serde_json::to_string(&label),
            };
            lines.push(
                line.map_err(|_| {
                    super::DatabaseError::DatabaseAccess("label export failed".into())
                })?,
            );
        }

        for (ref_, accounting) in transactions {
            let label = Label::Transaction(TransactionRecord { ref_, label: None, origin: None });
            lines.push(
                serde_json::to_string(&TransactionLine { label, accounting }).map_err(|_| {
                    super::DatabaseError::DatabaseAccess("label export failed".into())
                })?,
            );
        }

        Ok(lines.join("\n"))
    }
}

pub(crate) enum ImportMode {
    MissingOnly,
    ReplaceImported,
}

pub(crate) fn save(
    write: &WriteTransaction,
    transactions: BTreeMap<Txid, Accounting>,
    mode: ImportMode,
) -> Result<(), Error> {
    if transactions.is_empty() {
        return Ok(());
    }

    use crate::database::wallet_data::{TABLE, WalletData, WalletDataKey};

    // the local Payjoin ledger already identifies fees verified by this wallet
    let local = match mode {
        ImportMode::MissingOnly => None,
        ImportMode::ReplaceImported => {
            let data = write.open_table(TABLE)?;
            match data.get(WalletDataKey::PayjoinFees.as_str())?.map(|row| row.value()) {
                Some(WalletData::PayjoinFees(fees)) => Some(fees),
                None => Some(Default::default()),
                Some(_) => {
                    return Err(super::DatabaseError::DatabaseAccess(
                        "invalid Payjoin fee record".into(),
                    )
                    .into());
                }
            }
        }
    };

    let mut table = write.open_table(super::ACCOUNTING_TABLE)?;
    for (id, mut facts) in transactions {
        let key = TxId::from(id);
        if let Some(mut current) = table.get(key)?.map(|row| row.value()) {
            if local.as_ref().is_some_and(|fees| !fees.0.contains_key(&id)) {
                std::mem::swap(&mut facts, &mut current);
            }

            facts.protocol = current.protocol.or(facts.protocol);
            facts.fee = current.fee.or(facts.fee);
            facts.fee_share = current.fee_share.or(facts.fee_share);
            facts.value = current.value.or(facts.value);
            if matches!((facts.fee_share, facts.fee), (Some(share), Some(fee)) if share > fee) {
                return Err(
                    super::DatabaseError::DatabaseAccess("inconsistent fee share".into()).into()
                );
            }
        }

        table.insert(key, &facts)?;
    }

    Ok(())
}

impl Accounting {
    pub(crate) fn legacy_payjoin(share: u64) -> Self {
        Self { protocol: Some("payjoin".into()), fee_share: Some(share), ..Self::default() }
    }

    /// Record only the amounts that this wallet can attribute to the proposal
    pub(crate) fn payjoin(
        fee: Option<bitcoin::Amount>,
        value: i64,
        share: bitcoin::Amount,
    ) -> Self {
        Self {
            protocol: Some("payjoin".into()),
            value: Some(value),
            fee: fee.map(bitcoin::Amount::to_sat),
            fee_share: Some(share.to_sat()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        database::wallet_data::test_support::new_test_wallet_data_db, wallet::metadata::WalletId,
    };
    use serde_json::{Value, json};

    const ID: &str = "f91d0a8a78462bc59398f2c5d7a84fcff491c26ba54c4833478b202796c8aafd";

    #[test]
    fn payjoin_without_text_survives_restore_and_label_edit() {
        let (source, _source_dir) = new_test_wallet_data_db(WalletId::preview_new_random());
        let (target, _target_dir) = new_test_wallet_data_db(WalletId::preview_new_random());
        let amounts = PayjoinAmounts {
            requested: bitcoin::Amount::from_sat(100_000),
            sender_fee: bitcoin::Amount::from_sat(200),
        };
        let facts =
            Accounting::payjoin(Some(bitcoin::Amount::from_sat(300)), -100_200, amounts.sender_fee);
        let proposal = crate::database::wallet_data::ProposalAccounting { amounts, facts };
        source.save_payjoin_amounts(ID.parse().unwrap(), proposal).unwrap();
        assert!(source.labels.has_labels().unwrap());

        let backup = source.labels.export_jsonl().unwrap();
        target.labels.insert_missing_imported_labels(LabelBackup::parse(&backup).unwrap()).unwrap();
        let edit = json!({"type":"tx","ref":ID,"label":"Coffee"});
        target
            .labels
            .insert_imported_labels(LabelBackup::parse(&edit.to_string()).unwrap())
            .unwrap();
        let restored = target.labels.export_jsonl().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&restored).unwrap(),
            json!({
                "type":"tx","ref":ID,"label":"Coffee","protocol":"payjoin",
                "fee_share":200,"fee":300,"value":-100200
            })
        );
    }

    #[test]
    fn explicit_import_corrects_only_imported_fees() {
        let (db, _dir) = new_test_wallet_data_db(WalletId::preview_new_random());
        let txid = ID.parse().unwrap();
        let import = |share| {
            let line = json!({"type":"tx","ref":ID,"fee_share":share});
            db.labels
                .insert_imported_labels(LabelBackup::parse(&line.to_string()).unwrap())
                .unwrap();
        };
        import(0);
        import(75);
        assert_eq!(
            db.labels.wallet_fee(txid).unwrap(),
            WalletFee::Share(bitcoin::Amount::from_sat(75))
        );

        let amounts = PayjoinAmounts {
            requested: bitcoin::Amount::from_sat(100_000),
            sender_fee: bitcoin::Amount::from_sat(200),
        };
        let facts = Accounting::payjoin(None, -100_200, amounts.sender_fee);
        db.save_payjoin_amounts(
            txid,
            crate::database::wallet_data::ProposalAccounting { amounts, facts },
        )
        .unwrap();
        import(5);
        assert_eq!(db.labels.wallet_fee(txid).unwrap(), WalletFee::Share(amounts.sender_fee));
    }

    #[test]
    fn zero_share_and_protocol_are_independent() {
        for (fields, expected) in [
            (json!({"fee_share":0}), WalletFee::Share(bitcoin::Amount::ZERO)),
            (json!({"protocol":"coinjoin"}), WalletFee::UnknownShare),
            (json!({"protocol":"payjoin","fee":300}), WalletFee::UnknownShare),
            (json!({"label":"old"}), WalletFee::UnknownShare),
        ] {
            let (db, _dir) = new_test_wallet_data_db(WalletId::preview_new_random());
            let mut line = fields;
            line["type"] = json!("tx");
            line["ref"] = json!(ID);
            db.labels
                .insert_imported_labels(LabelBackup::parse(&line.to_string()).unwrap())
                .unwrap();
            assert_eq!(db.labels.wallet_fee(ID.parse().unwrap()).unwrap(), expected);
            assert_eq!(
                serde_json::from_str::<Value>(&db.labels.export_jsonl().unwrap()).unwrap(),
                line
            );
        }
    }

    #[test]
    fn inconsistent_import_keeps_existing_share_and_text() {
        let (db, _dir) = new_test_wallet_data_db(WalletId::preview_new_random());
        let original = json!({"type":"tx","ref":ID,"label":"Coffee","fee_share":200});
        let update = json!({"type":"tx","ref":ID,"label":"Other","fee":100});
        db.labels
            .insert_imported_labels(LabelBackup::parse(&original.to_string()).unwrap())
            .unwrap();

        assert!(
            db.labels
                .insert_imported_labels(LabelBackup::parse(&update.to_string()).unwrap())
                .is_err()
        );
        assert_eq!(
            serde_json::from_str::<Value>(&db.labels.export_jsonl().unwrap()).unwrap(),
            original
        );
    }

    #[test]
    fn accounting_table_keeps_its_stored_type_name() {
        use redb::{TypeName, Value as _};

        assert_eq!(
            super::super::Cbor::<Accounting>::type_name(),
            TypeName::new("Cbor<cove::database::wallet_data::label::accounting::Accounting>")
        );
    }

    #[test]
    fn invalid_fee_shares_are_rejected() {
        for share in [json!(-1), json!(301), json!(0.1)] {
            let line = json!({"type":"tx","ref":ID,"fee":300,"fee_share":share});
            assert!(LabelBackup::parse(&line.to_string()).is_err());
        }
    }
}
