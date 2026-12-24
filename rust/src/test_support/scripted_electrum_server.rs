//! An Electrum server that breaks its first connection on cue, over plain TCP or TLS, for tests of
//! requests that share one connection

#![allow(clippy::disallowed_methods, reason = "the fixture serves on its own threads")]

use std::{
    io::{BufRead as _, BufReader, Read, Write},
    net::{Shutdown, TcpListener, TcpStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use rustls::{ServerConnection, StreamOwned};
use serde_json::Value;

use super::{
    loaded_host_wait,
    tls_electrum_server::{response, self_signed, server_config},
};
use crate::node::tls::CertificateFingerprint;

/// How long the first request waits for others to join it on the connection
///
/// A client that shares the connection sends them well within this, and one that takes turns never
/// does. On a machine too busy for that, a freeze can go unnoticed, but nothing else fails
const OVERLAP: Duration = Duration::from_secs(1);

/// How long requests that joined get to start waiting for their replies. Too short can only miss a
/// freeze as well
const SETTLE: Duration = Duration::from_millis(100);

/// What the server does to its first connection once requests overlap on it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Script {
    /// Answers the first request, then the rest, the last one first
    AnswerFirstThenRest,
    /// Closes the connection without answering
    Close,
    /// Sends a line that isn't JSON in place of an answer
    Garbage,
    /// Agrees on a version on every connection and never answers anything else
    Silent,
}

/// How a client reaches the server
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Security {
    Plain,
    Tls,
}

pub(crate) struct ScriptedElectrumServer {
    pub(crate) port: u16,
    fingerprint: CertificateFingerprint,
    first_request: mpsc::Receiver<()>,
    connections: Arc<AtomicUsize>,
    received: Arc<Mutex<Vec<String>>>,
}

trait Stream: Read + Write {
    /// Ends the stream the way a server that closes in good order does
    fn close(&mut self) -> std::io::Result<()>;
}

impl Stream for TcpStream {
    fn close(&mut self) -> std::io::Result<()> {
        self.shutdown(Shutdown::Write)
    }
}

impl Stream for StreamOwned<ServerConnection, TcpStream> {
    fn close(&mut self) -> std::io::Result<()> {
        // without this the client reads an error, and only a clean end of the stream froze
        self.conn.send_close_notify();
        self.flush()?;
        self.sock.shutdown(Shutdown::Write)
    }
}

impl ScriptedElectrumServer {
    /// Plays `script` once `overlapping` requests have joined the first, and serves every later
    /// connection normally
    ///
    /// Its threads end with the test process
    pub(crate) fn start(security: Security, script: Script, overlapping: usize) -> Self {
        let (certificate, key) = self_signed("localhost");
        let fingerprint = CertificateFingerprint::of(&certificate);
        let config = server_config(certificate, key);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let connections = Arc::new(AtomicUsize::new(0));
        let accepted = connections.clone();
        let received = Arc::new(Mutex::new(Vec::new()));
        let log = received.clone();
        let (first_request_sent, first_request) = mpsc::channel();

        thread::spawn(move || {
            for tcp in listener.incoming() {
                // a client can leave before a busy machine gets here, and on macOS a socket whose
                // client left takes no options. Neither may stop the server
                let Ok(tcp) = tcp else { continue };
                let _ = tcp.set_nodelay(true);

                let is_first = accepted.fetch_add(1, Ordering::SeqCst) == 0;
                let config = config.clone();
                let received = log.clone();
                let first_request_sent = first_request_sent.clone();

                thread::spawn(move || {
                    let socket = tcp.try_clone().unwrap();
                    let stream: Box<dyn Stream> = match security {
                        Security::Plain => Box::new(tcp),
                        Security::Tls => {
                            let session = ServerConnection::new(config).unwrap();
                            Box::new(StreamOwned::new(session, tcp))
                        }
                    };

                    let mut connection =
                        Connection { reader: BufReader::new(stream), socket, received };
                    if is_first || script == Script::Silent {
                        connection.play(script, overlapping, &first_request_sent);
                    }

                    connection.serve();
                });
            }
        });

        Self { port, fingerprint, first_request, connections, received }
    }

    pub(crate) const fn fingerprint(&self) -> CertificateFingerprint {
        self.fingerprint
    }

    /// Blocks until the scripted connection's first request arrives
    pub(crate) fn wait_for_first_request(&self) {
        self.first_request
            .recv_timeout(loaded_host_wait(Duration::from_secs(1)))
            .expect("a first request");
    }

    /// How many connections clients have opened
    pub(crate) fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    /// How many requests for `method` have arrived, on any connection
    pub(crate) fn received(&self, method: &str) -> usize {
        self.received.lock().unwrap().iter().filter(|received| *received == method).count()
    }
}

struct Connection {
    reader: BufReader<Box<dyn Stream>>,
    /// The socket under the reader, for its timeouts
    socket: TcpStream,
    received: Arc<Mutex<Vec<String>>>,
}

impl Connection {
    /// Finishes reading a request into `line`, `false` when the read timed out or the client left
    fn read_request(&mut self, line: &mut Vec<u8>) -> bool {
        // a timeout keeps what has arrived in `line`, for the next read to finish
        if self.reader.read_until(b'\n', line).unwrap_or(0) == 0 || !line.ends_with(b"\n") {
            return false;
        }

        let request: Value = serde_json::from_slice(line).unwrap();
        self.received.lock().unwrap().push(request["method"].as_str().unwrap().to_string());
        true
    }

    /// Whether the write reached a client that is still there
    fn send(&mut self, text: &str) -> bool {
        let stream = self.reader.get_mut();
        stream.write_all(text.as_bytes()).and_then(|()| stream.flush()).is_ok()
    }

    fn answer(&mut self, request: &[u8]) -> bool {
        self.send(&response(&String::from_utf8_lossy(request)))
    }

    fn serve(&mut self) {
        let mut line = Vec::new();
        while self.read_request(&mut line) {
            if !self.answer(&line) {
                return;
            }
            line.clear();
        }
    }

    fn play(&mut self, script: Script, overlapping: usize, first_request_sent: &mpsc::Sender<()>) {
        let mut first = Vec::new();
        loop {
            if !self.read_request(&mut first) {
                return;
            }

            let request: Value = serde_json::from_slice(&first).unwrap();
            if request["method"] != "server.version" {
                break;
            }

            self.answer(&first);
            first.clear();
        }

        let _ = first_request_sent.send(());
        let mut rest = self.gather(overlapping);

        match script {
            Script::AnswerFirstThenRest => {
                self.answer(&first);
                thread::sleep(SETTLE);

                // a client that takes turns only sends them once it has the first answer
                let mut line = Vec::new();
                while rest.len() < overlapping && self.read_request(&mut line) {
                    rest.push(std::mem::take(&mut line));
                }

                // electrum-client wakes every request it is still waiting on for each answer, so
                // the one it reads for goes last to keep that from growing with the square
                let answers =
                    rest.iter().rev().map(|line| response(&String::from_utf8_lossy(line)));
                self.send(&answers.collect::<String>());
            }

            Script::Close => {
                let _ = self.reader.get_mut().close();
            }

            Script::Garbage => {
                self.send("this is not json\n");
            }

            Script::Silent => while self.read_request(&mut Vec::new()) {},
        }
    }

    /// Collects the requests that join the first one while it waits for its answer
    ///
    /// electrum-client can't write while a read is blocked, so this keeps ending the first
    /// request's reads with notifications until the others are through
    fn gather(&mut self, overlapping: usize) -> Vec<Vec<u8>> {
        self.socket.set_read_timeout(Some(Duration::from_millis(1))).unwrap();
        let mut requests = Vec::new();
        let mut line = Vec::new();
        let deadline = Instant::now() + OVERLAP;

        while requests.len() < overlapping && (Instant::now() < deadline || !requests.is_empty()) {
            while self.read_request(&mut line) {
                requests.push(std::mem::take(&mut line));
            }

            if !self.send("{\"jsonrpc\":\"2.0\",\"method\":\"test.tick\",\"params\":[]}\n") {
                break;
            }
        }

        self.socket.set_read_timeout(None).unwrap();
        thread::sleep(SETTLE);

        requests
    }
}
