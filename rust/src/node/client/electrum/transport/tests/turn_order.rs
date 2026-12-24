//! Who shares a failed reconnect. The tickets are taken by hand, so the order is exact

use super::*;

fn outage() -> Failure {
    Failure::Outage(Error::Message("reconnect failed".to_string()))
}

#[test]
fn only_requests_already_in_line_share_a_failed_reconnect() {
    let turns = Turns::new(0);
    let (first, second, third) = (turns.join(), turns.join(), turns.join());

    let error = first.run(|_| Err::<(), _>(outage())).unwrap_err();
    assert!(!is_not_sent(&error), "the request that failed was sent");

    for waiting in [second, third] {
        let error = waiting.run(|_| -> Result<u32, Failure> { panic!("sent") }).unwrap_err();
        assert!(is_not_sent(&error), "{error}");
        assert!(error.to_string().contains("was not sent"), "{error}");
    }

    // the outage is over for a request that arrives after it, which reaches the connection
    assert_eq!(turns.join().run(|requests| Ok(*requests + 1)).unwrap(), 1);
}

#[test]
fn a_failed_request_leaves_the_others_in_line_alone() {
    let turns = Turns::new(0);
    let (first, second) = (turns.join(), turns.join());

    let failed =
        first.run(|_| Err::<u32, _>(Failure::Request(Error::Protocol("no such tx".into()))));
    assert!(matches!(failed, Err(Error::Protocol(_))));

    assert_eq!(second.run(|requests| Ok(*requests + 1)).unwrap(), 1);
}
