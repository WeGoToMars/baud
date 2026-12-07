//! Sending local files over HTTPS: datastore files (`/folder/…`, authenticated by the session
//! cookie) and the device URLs of an `HttpNfcLease` (authenticated by the ticket in the URL).
//!
//! Neither takes ranges, so a failed transfer can't resume: it's retried once from the start
//! when nothing was sent yet (a refused or dropped connection), and fails otherwise.
//!
//! Behind vCenter, device URLs name the ESXi host that runs the import, whose (usually
//! self-signed) certificate isn't the one the connection pinned. Its fingerprint comes from
//! vCenter (`HostSystem.config.certificate`), over the trusted connection, so pinning it trusts
//! no more than the connection does. The session cookie only ever goes to the connection's host.

use std::time::Duration;

use baud_core::{Error, PlatformKind, Result, Trust};
use baud_image::{FileBody, Meter, Outgoing, guarded};
use reqwest::{Method, StatusCode, header};
use secrecy::{ExposeSecret, SecretString};
use url::Url;

use crate::convert::ctx;
use crate::xml::Node;

/// The longest one file may take to send (a large disk over a slow link).
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(24 * 3600);

/// The client a transfer goes through, and the session cookie when it goes to our own host.
pub struct Route {
    pub http: reqwest::Client,
    pub cookie: Option<SecretString>,
}

impl Route {
    /// For another host (an ESXi host behind vCenter): its pinned certificate, else one the
    /// OS trusts; never the cookie.
    pub fn other_host(fingerprint: Option<String>) -> Result<Self> {
        let trust = fingerprint.map_or(Trust::WebPki, Trust::PinSha256);
        Ok(Self {
            http: baud_net::http_client(&trust)?
                .build()
                .map_err(baud_net::error)?,
            cookie: None,
        })
    }
}

/// One file (or a byte range of one, an OVA member) to send.
pub struct Transfer<'a> {
    pub url: Url,
    pub method: Method,
    pub content_type: &'static str,
    /// `Overwrite: t`, which non-disk lease files want.
    pub overwrite: bool,
    pub file: &'a Outgoing,
}

fn refused(status: StatusCode, op: &'static str) -> Error {
    let message = match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            "the server refused the upload (no permission, or the session ended)".into()
        }
        StatusCode::NOT_FOUND => "the server has no such datastore, folder or import".into(),
        StatusCode::INSUFFICIENT_STORAGE => "the datastore is full".into(),
        s => format!("the server refused the upload ({s})"),
    };
    Error::Server {
        status: status.as_u16(),
        code: None,
        message,
        ctx: ctx(op),
    }
}

/// Streams the file; `meter` counts its bytes and carries cancellation, which (like a stall)
/// ends the request even while the server isn't reading.
pub async fn send(route: &Route, t: &Transfer<'_>, meter: &Meter, op: &'static str) -> Result<()> {
    let f = t.file;
    for attempt in 0..2 {
        let before = meter.done();
        let body = FileBody::open(&f.path, f.offset, f.len, meter.clone()).await?;
        let mut req = route
            .http
            .request(t.method.clone(), t.url.clone())
            .header(header::CONTENT_TYPE, t.content_type)
            .header(header::CONTENT_LENGTH, f.len)
            .timeout(TRANSFER_TIMEOUT)
            .body(reqwest::Body::wrap(body));
        if t.overwrite {
            req = req.header("Overwrite", "t");
        }
        if let Some(c) = &route.cookie {
            req = req.header(header::COOKIE, c.expose_secret());
        }
        let e = match guarded(baud_net::send(req, op, PlatformKind::Vsphere), meter).await {
            Ok(resp) if resp.status().is_success() => return Ok(()),
            Ok(resp) => return Err(refused(resp.status(), op)),
            Err(e) => e,
        };
        meter.progress().check()?;
        if attempt == 0 && meter.done() == before && matches!(e, Error::Network(_)) {
            continue;
        }
        return Err(e);
    }
    unreachable!("the second attempt returns")
}

/// The SHA-256 fingerprint of a host's certificate from `HostSystem.config.certificate`: PEM
/// text as an `ArrayOfByte` (or base64, as some servers send `xsd:base64Binary`).
pub fn cert_fingerprint(val: &Node) -> Option<String> {
    let bytes: Vec<u8> = if val.children.is_empty() {
        base64(&val.text)?
    } else {
        val.children
            .iter()
            .filter_map(|b| b.text.trim().parse::<i16>().ok())
            .map(|b| b as u8)
            .collect()
    };
    let pem = std::str::from_utf8(&bytes).ok()?;
    let body: String = pem
        .lines()
        .skip_while(|l| !l.starts_with("-----BEGIN CERTIFICATE"))
        .skip(1)
        .take_while(|l| !l.starts_with("-----END"))
        .collect();
    Some(baud_net::sha256_hex(&base64(&body)?))
}

/// Standard base64, whitespace ignored.
fn base64(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0);
    for c in s.bytes().filter(|c| !c.is_ascii_whitespace()) {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// vcsim's host certificate, read through vCenter; the expected value is
    /// `openssl x509 -outform der | shasum -a 256` of the same PEM.
    #[test]
    fn host_certificate_fingerprint_from_vcenter() {
        let doc = crate::xml::parse(include_str!("../../fixtures/vc_host_cert.xml")).unwrap();
        let resp = doc
            .path(&["Envelope", "Body", "RetrievePropertiesExResponse"])
            .unwrap();
        let (objs, _) = crate::convert::retrieve_result(resp);
        let host = objs.iter().find(|o| o.obj.kind == "HostSystem").unwrap();
        let val = host
            .props
            .iter()
            .find(|(k, _)| *k == "config.certificate")
            .and_then(|(_, v)| *v)
            .unwrap();
        assert_eq!(cert_fingerprint(val).as_deref(), Some(VCSIM_CERT_SHA256));
    }

    const VCSIM_CERT_SHA256: &str =
        "4c3d58c280ea08a0675379a8d53b7c776a8a40eed1804e1726395bd70723d4d8";

    /// A cancel stops an upload the server stopped reading, though the body is never
    /// asked for another frame (it waited out the 24-hour timeout). In virtual time.
    #[tokio::test(start_paused = true)]
    async fn a_cancel_stops_an_upload_the_server_stopped_reading() {
        use baud_core::{Phase, Progress};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/upload", listener.local_addr().unwrap());
        let (_hold, held) = std::sync::mpsc::channel::<()>();
        // Takes the connection and never reads from it.
        std::thread::spawn(move || {
            let _taken = listener.accept();
            let _ = held.recv();
        });
        let dir = baud_image::scratch_dir("baud-test-").unwrap();
        let file = Outgoing {
            name: "disk.vmdk".into(),
            path: dir.path().join("disk.vmdk"),
            offset: 0,
            len: 64 << 20,
        };
        std::fs::write(&file.path, vec![7u8; 64 << 20]).unwrap();
        let progress = Progress::ignore();
        let meter = Meter::new(progress.clone(), Phase::Uploading, None);
        let route = Route {
            http: reqwest::Client::new(),
            cookie: None,
        };
        let t = Transfer {
            url: Url::parse(&url).unwrap(),
            method: Method::PUT,
            content_type: "application/octet-stream",
            overwrite: false,
            file: &file,
        };
        // Cancels once nothing has moved for 10 s: the server's buffers are full.
        let cancel = async {
            let (mut seen, mut still) = (u64::MAX, 0);
            while still < 10 {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let done = meter.done();
                (seen, still) = (done, if done == seen { still + 1 } else { 0 });
            }
            progress.cancel();
            std::future::pending::<()>().await
        };
        let started = tokio::time::Instant::now();
        let r = tokio::select! {
            r = send(&route, &t, &meter, "upload") => r,
            () = cancel => unreachable!(),
        };
        assert!(matches!(r, Err(Error::Cancelled)), "{r:?}");
        let took = started.elapsed();
        assert!(took < Duration::from_secs(60), "stopped after {took:?}");
        assert!(meter.done() < 64 << 20);
    }
}
