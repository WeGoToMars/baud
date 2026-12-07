//! What baud's HTTP clients (Cloud Director, Proxmox VE, vSphere) and its console share: how a
//! server's certificate is trusted (`baud_core::Trust`), the HTTP client, the first-use certificate
//! check, turning transport errors into `baud_core::Error`, and the sign-in state
//! ([`SessionCell`]).
//!
//! A pin is the SHA-256 of the leaf certificate's DER bytes: what `openssl x509 -noout
//! -fingerprint -sha256`, `pvenode cert info` and the vSphere Client show. A renewed
//! certificate has a new one, which the clients report as [`Error::CertificateChanged`].
//! A `vmrc://` link names its server's certificate by SHA-1 instead (`Trust::PinSha1`).

mod session;
#[cfg(any(test, feature = "testing"))]
pub mod testing;

use std::sync::{Arc, Mutex};
use std::time::Instant;

use baud_core::tuning::{HTTP_CONNECT_TIMEOUT, HTTP_POOL_IDLE, HTTP_REQUEST_TIMEOUT};
use baud_core::{AuthError, Error, PlatformKind, Result, Trust};
use ring::digest::{Algorithm, SHA1_FOR_LEGACY_USE_ONLY, SHA256};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, OtherError};
use rustls_platform_verifier::BuilderVerifierExt;
use tracing::{Instrument, field::Empty};
use url::Url;

pub use crate::session::SessionCell;

/// Normalises `01:23:ab…` and `0123ab…` to 64 lowercase hex digits.
pub fn normalize_fingerprint(fp: &str) -> Option<String> {
    normalize_hex(fp, &SHA256)
}

/// `fp` as lowercase hex digits, if it is as long as a digest of `alg`.
fn normalize_hex(fp: &str, alg: &'static Algorithm) -> Option<String> {
    let hex: String = fp
        .chars()
        .filter(|c| !matches!(c, ':' | ' ' | '-'))
        .collect::<String>()
        .to_ascii_lowercase();
    let len = alg.output_len() * 2;
    (hex.len() == len && hex.chars().all(|c| c.is_ascii_hexdigit())).then_some(hex)
}

/// Formats a hexadecimal fingerprint as uppercase, colon-separated pairs.
pub fn display_fingerprint(hex: &str) -> String {
    hex.as_bytes()
        .chunks(2)
        .map(|p| std::str::from_utf8(p).unwrap_or("??").to_ascii_uppercase())
        .collect::<Vec<_>>()
        .join(":")
}

/// The SHA-256 of `der` as 64 lowercase hex digits, as pins are written.
pub fn sha256_hex(der: &[u8]) -> String {
    hex_digest(&SHA256, der)
}

fn hex_digest(alg: &'static Algorithm, der: &[u8]) -> String {
    let digest = ring::digest::digest(alg, der);
    digest.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// A rustls config that accepts what `trust` says, for the API clients and the console.
pub fn rustls_config(trust: &Trust) -> Result<rustls::ClientConfig> {
    let (fp, alg, name) = match trust {
        Trust::WebPki => return config(None),
        Trust::PinSha256(fp) => (fp, &SHA256, "SHA-256"),
        Trust::PinSha1(fp) => (fp, &SHA1_FOR_LEGACY_USE_ONLY, "SHA-1"),
    };
    match normalize_hex(fp, alg) {
        Some(fp) => config(Some(Check::Pin(alg, fp))),
        None => Err(Error::Tls(format!(
            "the pinned fingerprint isn't a valid {name} fingerprint"
        ))),
    }
}

/// The OS's verifier, or `check` on the leaf certificate alone.
fn config(check: Option<Check>) -> Result<rustls::ClientConfig> {
    let tls = |e: rustls::Error| Error::Tls(e.to_string());
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(tls)?;
    let builder = match check {
        None => builder.with_platform_verifier().map_err(tls)?,
        Some(check) => builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(LeafVerifier { check, provider })),
    };
    Ok(builder.with_no_client_auth())
}

/// A client for one server: baud's user agent, the usual timeouts and `trust`.
pub fn http_client(trust: &Trust) -> Result<reqwest::ClientBuilder> {
    Ok(builder().use_preconfigured_tls(rustls_config(trust)?))
}

pub const VCLOUD_REQUEST_ID: &str = "x-vmware-vcloud-request-id";

/// Sends one provider request. Use a fixed operation label: URLs can carry tickets.
pub async fn send(
    req: reqwest::RequestBuilder,
    operation: &str,
    platform: PlatformKind,
) -> Result<reqwest::Response> {
    let span = tracing::info_span!(
        "provider request",
        platform = platform.label(),
        operation,
        status = Empty,
        elapsed_ms = Empty,
        request_id = Empty,
    );
    let start = Instant::now();
    let result = req.send().instrument(span.clone()).await;
    let response = result.as_ref().ok();
    let status = response.map(|r| r.status().as_u16());
    let request_id = response
        .filter(|_| platform == PlatformKind::Vcd)
        .and_then(|r| r.headers().get(VCLOUD_REQUEST_ID))
        .and_then(|id| id.to_str().ok())
        .filter(|id| {
            id.len() == 36
                && id.bytes().enumerate().all(|(i, b)| match i {
                    8 | 13 | 18 | 23 => b == b'-',
                    _ => b.is_ascii_hexdigit(),
                })
        });
    span.record("status", status);
    span.record("elapsed_ms", start.elapsed().as_millis() as u64);
    span.record("request_id", request_id);
    result.map_err(error)
}

/// Reports a failure while cleaning up a live session or object.
pub fn warn_cleanup<T>(result: Result<T>, operation: &str) {
    if let Err(e) = result
        && !matches!(
            e,
            Error::Cancelled | Error::NotFound { .. } | Error::Auth(AuthError::SignedOut)
        )
    {
        tracing::warn!(operation, "provider cleanup failed");
    }
}

fn builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .user_agent(concat!("baud/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(HTTP_CONNECT_TIMEOUT)
        .timeout(HTTP_REQUEST_TIMEOUT)
        // A streaming body sent into a connection the server is closing can't be replayed.
        .pool_idle_timeout(HTTP_POOL_IDLE)
}

/// A transport error as `baud_core::Error`: a certificate problem says so, and a pin that no
/// longer matches names the new certificate. The URL is left out: some carry tickets.
pub fn error(e: reqwest::Error) -> Error {
    match tls_failure(&e) {
        Some(Failure::Changed(fingerprint)) => Error::CertificateChanged { fingerprint },
        Some(Failure::Other(message)) => Error::Tls(message),
        None => Error::Network(network_reason(&e.without_url())),
    }
}

/// What went wrong on the way to the server, in plain words: a common cause by its kind, else
/// the innermost cause's own words (reqwest's outer "error sending request" says nothing).
fn network_reason(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        return "The connection timed out.".into();
    }
    match chain(e).find_map(plain_cause) {
        Some(plain) => plain.into(),
        None => chain(e).last().unwrap_or(e).to_string(),
    }
}

/// What one cause in a transport error's chain means, when it's a common one.
fn plain_cause(err: &(dyn std::error::Error + 'static)) -> Option<&'static str> {
    use std::io::ErrorKind::*;
    let hyper = err.downcast_ref::<hyper::Error>();
    if hyper.is_some_and(hyper::Error::is_incomplete_message) {
        return Some("The connection was dropped.");
    }
    Some(
        match err.downcast_ref::<std::io::Error>().map(|io| io.kind()) {
            Some(ConnectionRefused) => "The server refused the connection.",
            Some(ConnectionReset | ConnectionAborted | BrokenPipe | UnexpectedEof) => {
                "The connection was dropped."
            }
            Some(NetworkUnreachable | HostUnreachable) => "The server can't be reached.",
            // hyper-util's connector says a name lookup failed only in its message: the OS's error
            // for it has no kind of its own.
            _ if err.to_string() == "dns error" => "The server's name couldn't be found.",
            _ => return None,
        },
    )
}

/// A reply's JSON body. The body is read first, so a connection that drops mid-reply is a
/// (retryable) network error, and only a body that arrived whole but doesn't parse is a
/// protocol error.
pub async fn json<T: serde::de::DeserializeOwned>(resp: reqwest::Response, op: &str) -> Result<T> {
    let body = resp.bytes().await.map_err(error)?;
    serde_json::from_slice(&body).map_err(|e| Error::Protocol(format!("{op}: {e}")))
}

/// A certificate problem anywhere in `e`'s chain (a console connect, say), worded for people:
/// a changed pin names the new certificate. `None` when `e` isn't one.
pub fn tls_message(e: &(dyn std::error::Error + 'static)) -> Option<String> {
    tls_failure(e).map(|f| match f {
        Failure::Changed(fp) => Changed(fp).to_string(),
        Failure::Other(message) => message,
    })
}

enum Failure {
    Changed(String),
    Other(String),
}

/// A rustls error somewhere in the chain (a changed pin, an untrusted certificate).
fn tls_failure(e: &(dyn std::error::Error + 'static)) -> Option<Failure> {
    let r = chain(e).find_map(|err| err.downcast_ref::<rustls::Error>())?;
    let rustls::Error::InvalidCertificate(CertificateError::Other(OtherError(o))) = r else {
        return Some(Failure::Other(r.to_string()));
    };
    Some(match o.downcast_ref::<Changed>() {
        Some(Changed(fp)) => Failure::Changed(fp.clone()),
        // The OS verifier's own words.
        None => Failure::Other(format!("The certificate isn't trusted. {o}")),
    })
}

/// `e` and its causes, outermost first. io::Error hides its payload from `source()`, and hyper
/// wraps rustls's io::Error in another one, so this descends into payloads instead.
fn chain<'a>(
    e: &'a (dyn std::error::Error + 'static),
) -> impl Iterator<Item = &'a (dyn std::error::Error + 'static)> {
    std::iter::successors(Some(e), |err| {
        match err
            .downcast_ref::<std::io::Error>()
            .and_then(|io| io.get_ref())
        {
            Some(inner) => Some(inner as &(dyn std::error::Error + 'static)),
            None => err.source(),
        }
    })
}

/// What [`check_certificate`] found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CertCheck {
    /// The OS trusts the certificate for this host: [`Trust::WebPki`].
    Trusted,
    /// Self-signed, an unknown CA or the wrong name: ask the user to compare this SHA-256
    /// (64 lowercase hex digits) with what the server's own tools show, then pin it.
    Untrusted { fingerprint: String },
}

/// Decides how a new connection should trust `endpoint`, before any credentials are sent:
/// nothing to pin if the OS trusts its certificate, else the fingerprint to ask about.
/// Network failures are errors.
pub async fn check_certificate(endpoint: &Url) -> Result<CertCheck> {
    let http = http_client(&Trust::WebPki)?;
    let http = http.redirect(reqwest::redirect::Policy::none()).build();
    // Any HTTP answer means the handshake was accepted.
    match http.map_err(error)?.get(endpoint.clone()).send().await {
        Ok(_) => Ok(CertCheck::Trusted),
        Err(e) if tls_failure(&e).is_some() => Ok(CertCheck::Untrusted {
            fingerprint: probe_fingerprint(endpoint).await?,
        }),
        Err(e) => Err(error(e)),
    }
}

/// Connects without trusting anything and returns the leaf certificate's SHA-256, for a
/// "trust this certificate?" prompt. No credentials are sent.
pub async fn probe_fingerprint(endpoint: &Url) -> Result<String> {
    probe(endpoint, &SHA256).await
}

/// [`probe_fingerprint`] for the leaf certificate's SHA-1, as uppercase colon-separated hex:
/// how a `vmrc://` link names it.
pub async fn probe_sha1(endpoint: &Url) -> Result<String> {
    let hex = probe(endpoint, &SHA1_FOR_LEGACY_USE_ONLY).await?;
    Ok(display_fingerprint(&hex))
}

/// One request that accepts any certificate and hashes the leaf with `alg`.
async fn probe(endpoint: &Url, alg: &'static Algorithm) -> Result<String> {
    let seen = Arc::new(Mutex::new(None));
    let cfg = config(Some(Check::Probe(alg, seen.clone())))?;
    let http = builder().use_preconfigured_tls(cfg);
    let http = http.redirect(reqwest::redirect::Policy::none()).build();
    let _ = http
        .map_err(error)?
        .get(endpoint.clone())
        .send()
        .await
        .map_err(error)?;
    let fp = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
    fp.ok_or_else(|| Error::Tls("the server presented no certificate".into()))
}

/// The verifier's report of a pin mismatch: the certificate's fingerprint.
#[derive(Debug)]
struct Changed(String);

impl std::fmt::Display for Changed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the server's certificate changed; it is now {}",
            display_fingerprint(&self.0)
        )
    }
}

impl std::error::Error for Changed {}

#[derive(Debug)]
enum Check {
    /// Only the certificate whose `alg` digest is this hex.
    Pin(&'static Algorithm, String),
    /// Accept anything and note its `alg` digest.
    Probe(&'static Algorithm, Arc<Mutex<Option<String>>>),
}

/// Checks or records the leaf fingerprint without validating the chain or host name, since
/// the pin names the exact certificate. Handshake signatures are still verified, so the peer
/// must hold the leaf's key.
#[derive(Debug)]
struct LeafVerifier {
    check: Check,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for LeafVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let der = end_entity.as_ref();
        match &self.check {
            // The new certificate is named by its SHA-256, as everywhere else.
            Check::Pin(alg, want) if *want != hex_digest(alg, der) => {
                let changed = OtherError(Arc::new(Changed(sha256_hex(der))));
                return Err(CertificateError::Other(changed).into());
            }
            Check::Pin(..) => {}
            Check::Probe(alg, seen) => {
                *seen.lock().unwrap_or_else(|e| e.into_inner()) = Some(hex_digest(alg, der))
            }
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algs = &self.provider.signature_verification_algorithms;
        verify_tls12_signature(message, cert, dss, algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algs = &self.provider.signature_verification_algorithms;
        verify_tls13_signature(message, cert, dss, algs)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(test)]
mod tests;
