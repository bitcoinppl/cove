use bitcoin::{Amount, Network, OutPoint, ScriptBuf};
use cove_fake_node::{FakeChain, TxLocation};

#[test]
fn child_pays_for_its_parent_but_not_unrelated_payments() {
    let chain = FakeChain::new(Network::Regtest);
    let script = ScriptBuf::new();
    let amount = Amount::from_sat(100_000);
    let parent = chain.pay(&script, amount);
    let unrelated = chain.pay(&script, amount);
    let mut child = chain.tx(parent).unwrap().tx;
    child.input[0].previous_output = OutPoint::new(parent, 0);
    let package_size = 2 * child.vsize() as u64;
    child.output[0].value = amount - Amount::from_sat(30 * package_size - 1_000);
    let child = chain.add_to_mempool(child);

    chain.mine_at_rate(1, 31);
    assert_eq!(chain.location(child), Some(TxLocation::Mempool));
    assert_eq!(chain.location(parent), Some(TxLocation::Mempool));

    let height = chain.mine_at_rate(1, 30);
    assert_eq!(chain.location(parent), Some(TxLocation::Confirmed { height }));
    assert_eq!(chain.location(child), Some(TxLocation::Confirmed { height }));
    assert_eq!(chain.location(unrelated), Some(TxLocation::Mempool));
}

#[test]
fn external_payment_has_a_retrievable_confirmed_input() {
    let chain = FakeChain::new(Network::Regtest);
    let fee = Amount::from_sat(90);
    let id = chain.pay_with_fee(&ScriptBuf::new(), Amount::from_sat(50_000), fee);
    let payment = chain.tx(id).unwrap();
    let funding = chain.tx(payment.tx.input[0].previous_output.txid).unwrap();

    assert_eq!(payment.location, TxLocation::Mempool);
    assert_eq!(funding.location, TxLocation::Confirmed { height: 1 });
    assert_eq!(funding.tx.output[0].value.to_sat(), 50_090);
    assert_eq!(chain.fee(&payment.tx), Some(fee));
}
