//! A TLS Electrum server with a self-signed certificate, speaking just enough of the protocol to
//! check a node and decode headers, for certificate pinning tests

#![allow(clippy::disallowed_methods, reason = "the fixture serves on its own threads")]

use std::{
    io::{BufRead as _, BufReader, ErrorKind, Write as _},
    net::{Shutdown, TcpListener, TcpStream},
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, RecvTimeoutError},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use rustls::{
    ServerConfig, ServerConnection, StreamOwned,
    pki_types::{CertificateDer, PrivateKeyDer},
};

use crate::node::tls::CertificateFingerprint;

pub(crate) const TEST_HEIGHT: usize = 840_000;

/// The version the server negotiates, so the client has to decode the 1.6 shape of
/// `blockchain.block.headers`
pub(crate) const PROTOCOL_VERSION: &str = "1.6";

const GENESIS_HEADER: &str = "0100000000000000000000000000000000000000000000000000000000000000000000003ba3edfd7a7b12b27ac72c3e67768f617fc81bc3888a51323a9fb8aa4b1e5e4a29ab5f49ffff001d1dac2b7c";

pub(crate) struct TlsElectrumServer {
    pub(crate) port: u16,
    fingerprint: CertificateFingerprint,
    hang_up: Arc<AtomicBool>,
    connections: Arc<AtomicUsize>,
    stop: mpsc::Sender<()>,
    worker: Option<JoinHandle<()>>,
}

/// A fresh self-signed certificate for `name`, and its key
pub(crate) fn self_signed(name: &str) -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
    let generated = rcgen::generate_simple_self_signed(vec![name.to_string()]).unwrap();

    (
        CertificateDer::from(generated.cert.der().to_vec()),
        PrivateKeyDer::try_from(generated.signing_key.serialize_der()).unwrap(),
    )
}

/// A TLS config presenting only `certificate`
pub(crate) fn server_config(
    certificate: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
) -> Arc<ServerConfig> {
    let config =
        ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certificate], key)
            .unwrap();

    Arc::new(config)
}

impl TlsElectrumServer {
    /// Serves on IPv4 loopback with a new self-signed certificate for `name`
    pub(crate) fn start(name: &str) -> Self {
        Self::start_on("127.0.0.1:0", name).expect("loopback binds")
    }

    /// Serves on IPv6 loopback, `None` where it's unavailable
    pub(crate) fn start_ipv6(name: &str) -> Option<Self> {
        Self::start_on("[::1]:0", name)
    }

    /// The fingerprint of the certificate the server presents
    pub(crate) const fn fingerprint(&self) -> CertificateFingerprint {
        self.fingerprint
    }

    /// Closes the connection after the next reply, so the caller has to reconnect, once, the way
    /// a dropped socket does
    pub(crate) fn hang_up_once(&self) {
        self.hang_up.store(true, Ordering::SeqCst);
    }

    /// How many connections clients have opened
    pub(crate) fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    fn start_on(bind: &str, name: &str) -> Option<Self> {
        let (certificate, key) = self_signed(name);
        let fingerprint = CertificateFingerprint::of(&certificate);

        let config = server_config(certificate, key);

        let listener = TcpListener::bind(bind).ok()?;
        let port = listener.local_addr().unwrap().port();
        let hang_up = Arc::new(AtomicBool::new(false));
        let server_hang_up = hang_up.clone();
        let connections = Arc::new(AtomicUsize::new(0));
        let accepted = connections.clone();

        listener.set_nonblocking(true).unwrap();
        let (stop, shutdown) = mpsc::channel();
        let worker = thread::spawn(move || {
            thread::scope(|scope| {
                let mut clients = Vec::new();

                while shutdown.try_recv().is_err() {
                    match listener.accept() {
                        Ok((tcp, _)) => {
                            accepted.fetch_add(1, Ordering::SeqCst);

                            // some platforms inherit the listener's nonblocking mode
                            tcp.set_nonblocking(false).unwrap();

                            // a strong reference here would keep a deliberate hang-up alive
                            let tcp = Arc::new(tcp);
                            clients.push(Arc::downgrade(&tcp));
                            let config = config.clone();
                            let hang_up = server_hang_up.clone();
                            scope.spawn(move || serve(config, &tcp, &hang_up));
                        }

                        Err(error) if error.kind() == ErrorKind::WouldBlock => {
                            if shutdown.recv_timeout(Duration::from_millis(5))
                                != Err(RecvTimeoutError::Timeout)
                            {
                                break;
                            }
                        }

                        Err(_) => break,
                    }
                }

                // wake idle TLS reads before the scope joins its connection threads
                for client in clients.iter().filter_map(Weak::upgrade) {
                    let _ = client.shutdown(Shutdown::Both);
                }
            });
        });

        Some(Self { port, fingerprint, hang_up, connections, stop, worker: Some(worker) })
    }
}

impl Drop for TlsElectrumServer {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(worker) = self.worker.take() {
            worker.join().expect("TLS server stopped");
        }
    }
}

fn serve(config: Arc<ServerConfig>, tcp: &TcpStream, hang_up: &AtomicBool) {
    let Ok(session) = ServerConnection::new(config) else { return };
    let mut reader = BufReader::new(StreamOwned::new(session, tcp));
    let mut line = String::new();

    while reader.read_line(&mut line).unwrap_or(0) > 0 {
        if reader.get_mut().write_all(response(&line).as_bytes()).is_err() {
            return;
        }

        let _ = reader.get_mut().flush();
        if hang_up.swap(false, Ordering::SeqCst) {
            return;
        }

        line.clear();
    }
}

/// The reply line for a request line
pub(crate) fn response(request: &str) -> String {
    let request: serde_json::Value = serde_json::from_str(request).unwrap_or_default();
    let id = request.get("id").cloned().unwrap_or(serde_json::Value::Null);
    let method = request.get("method").and_then(serde_json::Value::as_str).unwrap_or_default();

    let result = match method {
        "server.version" => serde_json::json!(["cove test server", PROTOCOL_VERSION]),
        // the 1.6 shape, which a server that negotiated 1.6 sends
        "blockchain.block.headers" => {
            serde_json::json!({ "count": 1, "max": 2016, "headers": [GENESIS_HEADER] })
        }
        _ => serde_json::json!({ "height": TEST_HEIGHT, "hex": GENESIS_HEADER }),
    };

    let reply = serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result });
    format!("{reply}\n")
}
