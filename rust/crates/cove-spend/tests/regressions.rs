use cove_spend::backup::{FrameError, Header, parse, validate_payload_version};
use cove_spend::backup_policy::{
    CommandClass, ConfiguredWriter, ConfiguredWrites, Decision, PauseReason, PolicyBody,
};
use cove_spend::balance::{Shortfall, SpendableBalanceCheck, shortfall, spendable_balance_check};
use cove_spend::fee_bump::{
    fee_for_rate, fee_rate_covering, minimum_fee, minimum_fee_rate, round_up_to_step,
};
use cove_spend::max::{
    CoinEntry, MINIMUM_CHANGE, Unfunded, after_fee, coin_entry, lower_estimate, recipient_amount,
    soft_maximum,
};
use cove_spend::output::{Output, is_coinbase_mature};

#[test]
fn spend_compares_and_subtracts_before_narrowing() {
    let max = u64::MAX;
    assert_eq!(spendable_balance_check(max, Some(1), max), SpendableBalanceCheck::ExceedsBalance);
    assert_eq!(shortfall(max, Some(1), max), Shortfall::Spend(1));
    assert_eq!(shortfall(max, Some(max), 0), Shortfall::Spend(2 * u128::from(max)));
    assert_eq!(shortfall(max, None, 1), Shortfall::Amount(max - 1));
    assert_eq!(
        spendable_balance_check(max - 1, Some(1), max),
        SpendableBalanceCheck::WithinBalance
    );
    assert_eq!(spendable_balance_check(max, None, max), SpendableBalanceCheck::MissingFeeTotal);
}

#[test]
fn rates_saturate_only_after_scaling_and_division() {
    assert_eq!(fee_rate_covering(u64::MAX, u64::MAX), 1000);
    assert_eq!(fee_for_rate(1000, u64::MAX), u64::MAX);
    assert_eq!(minimum_fee(0, u64::MAX), 1 << 62);
    assert_eq!(minimum_fee(u64::MAX, 1), u64::MAX);
    assert_eq!(round_up_to_step(u64::MAX - 1), u64::MAX);
    assert_eq!(fee_rate_covering(1, 0), 1000);
    assert_eq!(minimum_fee_rate(1410, 564, 440), 3475);
    assert_eq!(minimum_fee_rate(u64::MAX, u64::MAX, 1 << 63), 2250);
}

#[test]
fn a_quoted_rate_covers_the_fee_across_step_and_integer_boundaries() {
    for weight in [1, 4, 25, 440, 564, 999, 1000, 1001, 4_000_000, u64::MAX] {
        let mut previous = 0;

        for fee in [0, 1, 24, 25, 26, 1410, 2_100_000_000_000_000, u64::MAX / 1000 + 1, u64::MAX] {
            let rate = fee_rate_covering(fee, weight);
            assert!(rate >= previous);
            previous = rate;

            if u128::from(fee) * 1000 <= u128::from(weight) * u128::from(u64::MAX) {
                assert!(fee_for_rate(rate, weight) >= fee);
            } else {
                assert_eq!(rate, u64::MAX);
            }
        }
    }
}

#[test]
fn coinbase_counts_its_own_block_and_honors_locks() {
    assert!(!is_coinbase_mature(50, 49));
    assert!(!is_coinbase_mature(50, 148));
    assert!(is_coinbase_mature(50, 149));
    assert!(is_coinbase_mature(0, u32::MAX));
    assert!(!Output::Coinbase { height: Some(0), tip: u32::MAX }.is_spendable(true));
    assert!(!Output::Coinbase { height: None, tip: u32::MAX }.is_spendable(false));
    assert!(Output::Unconfirmed { internal: true }.is_spendable(false));
}

#[test]
fn write_lane_requires_current_generation_and_matching_delete_authority() {
    type Command = CommandClass<u64, u64, u64, ()>;
    let policy = PolicyBody::Configured {
        op: Some(ConfiguredWrites { claim: 55, kind: ConfiguredWriter::RowDelete }),
    };
    let decide = |command: Command| -> Decision<()> {
        policy.decide(11, &command, |ids: &Vec<u64>, id| ids.contains(id))
    };

    assert_eq!(decide(Command::SourceCleanup { generation: 10 }), Decision::Stale);
    assert_eq!(decide(Command::Ordinary { generation: 11 }), Decision::Run);
    let delete = |claim| Command::RowDelete { claim, authorization: (), record_id: 77 };
    assert_eq!(decide(delete(54)), Decision::Stale);
    assert_eq!(decide(delete(55)), Decision::Run);

    let closed: PolicyBody<u64, u64, ()> = PolicyBody::Closed(PauseReason::LocalReset);
    assert_eq!(closed.decide(11, &delete(55), |_, _| false), Decision::<()>::Stale);

    let finishing = PolicyBody::FinishingDisable {
        namespace_id: 1,
        other_namespace_ids: vec![2],
        op: Some(55),
    };
    let turn_off = |namespace_id| Command::TurnOffDelete { claim: 55, namespace_id };
    assert_eq!(finishing.decide(11, &turn_off(1), |ids, id| ids.contains(id)), Decision::<()>::Run);
    assert_eq!(finishing.decide(11, &turn_off(2), |ids, id| ids.contains(id)), Decision::<()>::Run);
    assert_eq!(
        finishing.decide(11, &turn_off(3), |ids, id| ids.contains(id)),
        Decision::<()>::Stale
    );
}

#[test]
fn framing_rejects_short_and_trailing_payloads() {
    let mut header = Header { salt: [7; 16], nonce: [8; 24], payload_len: u32::MAX };
    assert_eq!(parse(&header.encode()), Err(FrameError::Truncated));
    header.payload_len = 1;
    let mut bytes = header.encode().to_vec();
    assert_eq!(&bytes[..5], b"COVB\x04");
    assert_eq!(&bytes[5..21], &[7; 16]);
    assert_eq!(&bytes[21..45], &[8; 24]);
    assert_eq!(&bytes[45..], &[1, 0, 0, 0]);
    bytes.push(9);
    assert_eq!(parse(&bytes), Ok((header, &[9][..])));
    bytes.push(0);
    assert_eq!(parse(&bytes), Err(FrameError::InvalidFormat));
    assert_eq!(validate_payload_version(0), Err(FrameError::InvalidFormat));
    assert_eq!(validate_payload_version(2), Ok(()));
    assert_eq!(validate_payload_version(3), Err(FrameError::UnsupportedPayloadVersion(3)));
}

#[test]
fn max_lowers_an_estimate_by_its_shortfall_and_always_stops() {
    assert_eq!(after_fee(1_000, 1_000), Some(0));
    assert_eq!(after_fee(999, 1_000), None);

    assert_eq!(lower_estimate(900, Unfunded { needed: 1_010, available: 1_000 }), Some(890));
    assert_eq!(lower_estimate(10, Unfunded { needed: 1_010, available: 1_000 }), Some(0));
    assert_eq!(lower_estimate(9, Unfunded { needed: 1_010, available: 1_000 }), None);

    // no shortfall must stop the search instead of trying the same estimate again
    assert_eq!(lower_estimate(900, Unfunded { needed: 1_000, available: 1_000 }), None);
    assert_eq!(lower_estimate(900, Unfunded { needed: 999, available: 1_000 }), None);
    assert_eq!(lower_estimate(u64::MAX, Unfunded { needed: u64::MAX, available: 0 }), Some(0));

    assert_eq!(recipient_amount(u64::MAX, 890), 890);
    assert_eq!(recipient_amount(889, 890), 889);
}

#[test]
fn a_coin_amount_becomes_max_only_when_its_change_is_not_worth_keeping() {
    let maximum = 10_000;
    let limit = maximum - MINIMUM_CHANGE;
    assert_eq!(soft_maximum(maximum), Some(limit));
    assert_eq!(coin_entry(limit, maximum), CoinEntry::Amount(limit));
    assert_eq!(coin_entry(limit + 1, maximum), CoinEntry::Max(maximum));
    assert_eq!(coin_entry(u64::MAX, maximum), CoinEntry::Max(maximum));

    assert_eq!(soft_maximum(MINIMUM_CHANGE), None);
    assert_eq!(coin_entry(MINIMUM_CHANGE - 1, MINIMUM_CHANGE), CoinEntry::Amount(599));
    assert_eq!(coin_entry(MINIMUM_CHANGE, MINIMUM_CHANGE), CoinEntry::Max(600));
    assert_eq!(coin_entry(5, 0), CoinEntry::Amount(5));
}
