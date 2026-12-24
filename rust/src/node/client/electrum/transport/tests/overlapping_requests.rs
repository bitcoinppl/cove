//! Requests that share one connection, which electrum-client froze when the request reading for
//! all of them left without another taking over

use std::{
    collections::BTreeMap,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use bdk_electrum::electrum_client::{Batch, ConfigBuilder};

use super::*;
use crate::test_support::loaded_host_wait;

const FIRST: &str = "the first request";
const JOINING: &str = "the joining batch";

/// How long the requests get to finish, which includes the 2 seconds electrum-client waits before
/// it reconnects. A frozen request never finishes
fn finish_limit() -> Duration {
    loaded_host_wait(Duration::from_secs(5))
}

/// How many requests join the first one where the reader hands over to them
///
/// The reader told each of them to take over, one by one, before it let go of the connection, so
/// this many kept it holding on long after the one that woke had tried and gone back to waiting.
/// That isn't a strict proof of the ordering: a thread that took as long to wake as the reader took
/// to go through all of these would miss the freeze. It makes the gap far longer than a wake-up
const HANDOVER: usize = 20_000;

/// Starts one request and then a batch of `joining` on the same connection, and checks that both
/// finish and that the connection still works
fn overlapping_requests_finish(security: Security, script: Script, joining: usize) -> usize {
    let server = ScriptedElectrumServer::start(security, script, joining);
    let transport = Arc::new(transport(&server, security, ClientPurpose::Standard));
    let (done, finished) = mpsc::channel();

    let (first, first_done) = (transport.clone(), done.clone());
    thread::spawn(move || {
        let result = first.block_headers_subscribe().map(|header| header.height);
        let _ = first_done.send((FIRST, result.map(|height| format!("height {height}"))));
    });

    server.wait_for_first_request();
    let second = transport.clone();
    thread::spawn(move || {
        let mut batch = Batch::default();
        for _ in 0..joining {
            batch.raw("server.ping".to_string(), Vec::new());
        }

        let result = second.batch_call(&batch);
        let _ = done.send((JOINING, result.map(|replies| format!("{} replies", replies.len()))));
    });

    let mut outcomes =
        BTreeMap::from([(FIRST, "froze".to_string()), (JOINING, "froze".to_string())]);
    let deadline = Instant::now() + finish_limit();
    while let Ok((name, result)) =
        finished.recv_timeout(deadline.saturating_duration_since(Instant::now()))
    {
        outcomes.insert(name, result.unwrap_or_else(|error| error.to_string()));
    }

    let answered = BTreeMap::from([
        (FIRST, format!("height {TEST_HEIGHT}")),
        (JOINING, format!("{joining} replies")),
    ]);
    assert_eq!(outcomes, answered, "on a {security:?} connection");

    assert_eq!(transport.block_headers_subscribe().unwrap().height, TEST_HEIGHT);
    server.connections()
}

/// How long a read may wait on the silent server's connections
const SILENCE: Duration = Duration::from_secs(1);

/// Connects with sockets that give up after [`SILENCE`]
fn connect_impatiently(
    server: &ScriptedElectrumServer,
    security: Security,
) -> Result<Transport, String> {
    let port = server.port;
    match security {
        Security::Plain => {
            let config = ConfigBuilder::new().timeout(Some(SILENCE)).build();
            connect(&format!("tcp://127.0.0.1:{port}"), config)
                .map(Transport::from)
                .map_err(|error| error.to_string())
        }

        Security::Tls => {
            let target = Target::parse(&format!("ssl://localhost:{port}")).unwrap();
            let (trust, route) = (pinned(server.fingerprint()), NetworkRoute::Direct);
            Pinned::connect(target, trust, route, ClientPurpose::Standard, SILENCE)
                .map(Transport::from)
                .map_err(|error| error.to_string())
        }
    }
}

/// Repeats `attempt` until it gives a value or the test has waited long enough
fn retry_until<T, E>(mut attempt: impl FnMut() -> Result<T, E>) -> Result<T, E> {
    let deadline = Instant::now() + finish_limit();
    loop {
        match attempt() {
            Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
            result => return result,
        }
    }
}

fn silent_server_ends_every_request(security: Security) {
    let server = ScriptedElectrumServer::start(security, Script::Silent, 0);

    // opening a connection is held to the same short timeout, which a busy machine can miss. The
    // server takes connections in order, so by now it has counted every failed attempt
    let transport = retry_until(|| connect_impatiently(&server, security)).unwrap();
    let opened = server.connections();

    let waiting = transport.turns.join();
    let started = Instant::now();
    let error = transport.block_headers_subscribe().unwrap_err();
    let elapsed = started.elapsed();

    // one wait on the first connection and one on its replacement, less some room for timers
    assert!(elapsed >= SILENCE * 3 / 2, "gave up after {elapsed:?}: {error}");
    assert!(elapsed < finish_limit(), "took {elapsed:?}");
    assert!(!is_not_sent(&error), "{error}");

    // a busy server can still be about to take the replacement
    let reconnects = retry_until(|| match server.connections() - opened {
        0 => Err(0),
        reconnects => Ok(reconnects),
    });
    assert_eq!(reconnects, Ok(1));

    // a request that was already in line doesn't sit through the same waits
    let error = waiting.run(|_| -> Result<(), Failure> { panic!("sent") }).unwrap_err();
    assert!(is_not_sent(&error), "{error}");
}

#[test]
fn a_silent_server_ends_every_request_on_a_default_connection() {
    silent_server_ends_every_request(Security::Plain);
}

#[test]
fn a_silent_server_ends_every_request_on_a_pinned_connection() {
    silent_server_ends_every_request(Security::Tls);
}

#[test]
fn a_reader_that_finishes_hands_over_on_a_default_connection() {
    let connections =
        overlapping_requests_finish(Security::Plain, Script::AnswerFirstThenRest, HANDOVER);
    assert_eq!(connections, 1, "reconnected without a failure");
}

#[test]
fn a_reader_that_finishes_hands_over_on_a_pinned_connection() {
    let connections =
        overlapping_requests_finish(Security::Tls, Script::AnswerFirstThenRest, HANDOVER);
    assert_eq!(connections, 1, "reconnected without a failure");
}

#[test]
fn a_closed_default_connection_frees_every_request() {
    let connections = overlapping_requests_finish(Security::Plain, Script::Close, 3);
    assert_eq!(connections, 2, "didn't share one reconnect");
}

#[test]
fn a_closed_pinned_connection_frees_every_request() {
    let connections = overlapping_requests_finish(Security::Tls, Script::Close, 3);
    assert_eq!(connections, 2, "didn't share one reconnect");
}

#[test]
fn a_malformed_reply_frees_every_request_on_a_default_connection() {
    let connections = overlapping_requests_finish(Security::Plain, Script::Garbage, 3);
    assert_eq!(connections, 2, "didn't share one reconnect");
}

#[test]
fn a_malformed_reply_frees_every_request_on_a_pinned_connection() {
    let connections = overlapping_requests_finish(Security::Tls, Script::Garbage, 3);
    assert_eq!(connections, 2, "didn't share one reconnect");
}
