//! A scripted local server for the clients' tests: a closure answers each request, one request
//! per connection, on 127.0.0.1. It serves until the test process exits. [`Sessions`] plays the
//! server's side of signing in and counts the logins.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use url::Url;

/// A throwaway self-signed certificate for `localhost`/127.0.0.1, made for these tests.
const CERT: &str = include_str!("../fixtures/tls_localhost_cert.pem");
const KEY: &str = include_str!("../fixtures/tls_localhost_key.pem");
/// The SHA-256 fingerprint of [`tls_server`]'s certificate, for clients that pin it.
pub const CERT_SHA256: &str = "3781391b761248f8af2d981367ec12c45fefcf7538a28ee79b12bb32f52a91d7";
/// Its SHA-1 (`openssl x509 -noout -fingerprint -sha1`), as a `vmrc://` link names it.
pub const CERT_SHA1: &str = "FA:DC:81:43:E0:FD:0D:CD:84:8E:7F:DE:37:03:25:54:3B:F4:0B:B1";

pub struct Req {
    pub method: String,
    /// Path and query, e.g. `/api2/json/cluster/resources?type=vm`.
    pub path: String,
    /// Names in lower case.
    pub headers: HashMap<String, String>,
    pub body: String,
}

pub struct Resp {
    status: u16,
    reason: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl Resp {
    pub fn new(status: u16, body: impl Into<String>) -> Self {
        let body: String = body.into();
        Self {
            status,
            reason: "X".into(),
            headers: vec![("content-length".into(), body.len().to_string())],
            body,
        }
    }

    /// No `content-length`: the body ends only when the connection closes.
    pub fn without_length(mut self) -> Self {
        self.headers.retain(|(k, _)| k != "content-length");
        self
    }

    /// Claims more bytes than it sends, then closes: a connection that drops mid-reply.
    pub fn cut_short(self) -> Self {
        let claimed = self.body.len() + 16;
        self.without_length()
            .header("content-length", claimed.to_string())
    }

    /// The reason phrase, where Proxmox puts its error messages.
    pub fn reason(self, reason: &str) -> Self {
        let reason = reason.into();
        Self { reason, ..self }
    }

    pub fn header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
}

/// A running server: where it listens and how many requests it has read.
pub struct Server {
    pub url: Url,
    requests: Arc<AtomicUsize>,
}

impl Server {
    pub fn requests(&self) -> usize {
        self.requests.load(SeqCst)
    }
}

type Handler = dyn Fn(&Req) -> Resp + Send + Sync;

/// A TLS server's side with the throwaway certificate, for a test's own server.
pub fn server_config() -> rustls::ServerConfig {
    let cert = CertificateDer::from_pem_slice(CERT.as_bytes()).unwrap();
    let key = PrivateKeyDer::from_pem_slice(KEY.as_bytes()).unwrap();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .unwrap()
}

/// HTTPS with the throwaway certificate.
pub fn tls_server(handler: impl Fn(&Req) -> Resp + Send + Sync + 'static) -> Server {
    let (cfg, handler): (_, Arc<Handler>) = (Arc::new(server_config()), Arc::new(handler));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let requests = Arc::new(AtomicUsize::new(0));
    let count = requests.clone();
    std::thread::spawn(move || {
        for sock in listener.incoming().flatten() {
            let (cfg, handler, count) = (cfg.clone(), handler.clone(), count.clone());
            // The handshake happens on the first read; a client that refuses the certificate
            // ends it there.
            std::thread::spawn(move || {
                if let Ok(conn) = rustls::ServerConnection::new(cfg) {
                    answer(rustls::StreamOwned::new(conn, sock), &*handler, &count);
                }
            });
        }
    });
    let url = Url::parse(&format!("https://127.0.0.1:{port}/")).unwrap();
    Server { url, requests }
}

/// Reads one request, answers it and closes the connection.
fn answer(mut s: impl Read + Write, handler: &Handler, count: &AtomicUsize) {
    let Some(req) = read_req(&mut s) else {
        return;
    };
    count.fetch_add(1, SeqCst);
    let r = handler(&req);
    let headers: String = r
        .headers
        .iter()
        .map(|(k, v)| format!("{k}: {v}\r\n"))
        .collect();
    let (status, reason) = (r.status, r.reason);
    let head = format!("HTTP/1.1 {status} {reason}\r\nconnection: close\r\n{headers}\r\n");
    let _ = s.write_all(head.as_bytes());
    let _ = s.write_all(r.body.as_bytes());
    let _ = s.flush();
}

fn read_req(s: &mut impl Read) -> Option<Req> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if s.read(&mut byte).ok()? == 0 {
            return None;
        }
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let (method, path) = (first.next()?.to_owned(), first.next()?.to_owned());
    let headers: HashMap<String, String> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    let len = headers.get("content-length").and_then(|l| l.parse().ok());
    let mut body = vec![0u8; len.unwrap_or(0)];
    s.read_exact(&mut body).ok()?;
    let body = String::from_utf8_lossy(&body).into_owned();
    Some(Req {
        method,
        path,
        headers,
        body,
    })
}

/// Signing in, as the server sees it: login `n` hands out token `n`. [`Self::expire`] ends
/// the sessions so far, and after [`Self::refuse`] every login and token is refused.
#[derive(Default)]
pub struct Sessions {
    logins: AtomicUsize,
    expired: AtomicUsize,
    refused: AtomicBool,
    /// Requests seen with an ended session, and how many to hold until they've all arrived.
    stale: Mutex<(usize, usize)>,
    arrived: Condvar,
}

impl Sessions {
    /// Counts a login: the new token's number, or `None` when refused.
    pub fn login(&self) -> Option<usize> {
        let n = self.logins.fetch_add(1, SeqCst) + 1;
        (!self.refused.load(SeqCst)).then_some(n)
    }

    /// Whether a request with this token is signed in.
    pub fn valid(&self, token: Option<usize>) -> bool {
        if self.refused.load(SeqCst) {
            return false;
        }
        if token.is_some_and(|n| n > self.expired.load(SeqCst)) {
            return true;
        }
        let mut stale = self.stale.lock().unwrap();
        stale.0 += 1;
        self.arrived.notify_all();
        let wait = Duration::from_secs(30);
        let (stale, waited) = self
            .arrived
            .wait_timeout_while(stale, wait, |(seen, hold)| seen < hold)
            .unwrap();
        drop(stale);
        // Dropping the connection fails the call, and with it a test whose calls never met.
        assert!(!waited.timed_out(), "the held calls never arrived together");
        false
    }

    pub fn logins(&self) -> usize {
        self.logins.load(SeqCst)
    }

    /// Ends every session so far. The first `together` requests that use one are refused only
    /// once all of them have arrived (30 s at most), so that many calls see the end at once.
    pub fn expire(&self, together: usize) {
        *self.stale.lock().unwrap() = (0, together);
        self.expired.store(self.logins(), SeqCst);
    }

    pub fn refuse(&self) {
        self.refused.store(true, SeqCst);
    }
}
