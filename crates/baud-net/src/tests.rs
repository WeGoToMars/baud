use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::Duration;

use baud_core::AuthError;

use super::*;
use crate::testing::{CERT_SHA1, CERT_SHA256, Resp, tls_server};

#[test]
fn fingerprints_normalize() {
    let colons = "01:23:45:67:89:AB:CD:EF:01:23:45:67:89:AB:CD:EF:01:23:45:67:89:AB:CD:EF:01:23:45:67:89:AB:CD:EF";
    let hex = normalize_fingerprint(colons).unwrap();
    assert_eq!(
        hex,
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
    );
    assert_eq!(display_fingerprint(&hex), colons);
    assert_eq!(normalize_fingerprint("0123ab"), None);
    assert_eq!(normalize_fingerprint(&"zz".repeat(32)), None);
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

/// A pin that no longer matches says which certificate the server shows now, so the
/// app can offer to trust it. It used to be a sentence that said "add the connection again".
#[tokio::test]
async fn a_changed_certificate_names_the_new_one() {
    let url = tls_server(|_| Resp::new(401, "")).url;
    let pinned = |fp: String| http_client(&Trust::PinSha256(fp)).unwrap().build().unwrap();
    let err = pinned("00".repeat(32))
        .get(url.clone())
        .send()
        .await
        .unwrap_err();
    // What the console shows: words, not rustls's debug text.
    let shown = format!(
        "the server's certificate changed; it is now {}",
        display_fingerprint(CERT_SHA256)
    );
    assert_eq!(tls_message(&err), Some(shown));
    match error(err) {
        Error::CertificateChanged { fingerprint } => assert_eq!(fingerprint, CERT_SHA256),
        other => panic!("expected a changed certificate, got {other:?}"),
    }
    // The right pin connects, with colons or without.
    let right = display_fingerprint(CERT_SHA256);
    let resp = pinned(right).get(url).send().await.unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
}

/// A `vmrc://` link names its server's certificate by SHA-1: the probe reads it as links write
/// it, and a SHA-1 pin admits that certificate alone, naming another by its SHA-256.
#[tokio::test]
async fn a_sha1_pin_admits_its_certificate_alone() {
    let url = tls_server(|_| Resp::new(401, "")).url;
    assert_eq!(probe_sha1(&url).await.unwrap(), CERT_SHA1);
    let pinned = |fp: String| http_client(&Trust::PinSha1(fp)).unwrap().build().unwrap();
    let resp = pinned(CERT_SHA1.into()).get(url.clone()).send().await;
    assert_eq!(resp.unwrap().status(), reqwest::StatusCode::UNAUTHORIZED);
    let err = pinned("00".repeat(20)).get(url).send().await.unwrap_err();
    match error(err) {
        Error::CertificateChanged { fingerprint } => assert_eq!(fingerprint, CERT_SHA256),
        other => panic!("expected a changed certificate, got {other:?}"),
    }
}

/// A connection that drops while a reply's body arrives is a network error, which callers
/// retry; a body that arrived whole but isn't JSON is the server's mistake.
#[tokio::test]
async fn a_cut_body_is_a_network_error_and_a_bad_one_is_not() {
    let url = tls_server(|req| match req.path.as_str() {
        "/cut" => Resp::new(200, r#"{"a":1}"#).cut_short(),
        "/bad" => Resp::new(200, "<html>"),
        _ => Resp::new(200, r#"{"a":1}"#),
    })
    .url;
    let http = http_client(&Trust::PinSha256(CERT_SHA256.into()))
        .unwrap()
        .build()
        .unwrap();
    let read = |path: &str| {
        let (http, url) = (http.clone(), url.join(path).unwrap());
        async move { json::<serde_json::Value>(http.get(url).send().await.unwrap(), "op").await }
    };
    assert_eq!(read("/ok").await.unwrap()["a"], 1);
    let cut = read("/cut").await.unwrap_err();
    assert!(
        matches!(cut, Error::Network(_)) && cut.is_retryable(),
        "{cut:?}"
    );
    assert!(matches!(read("/bad").await, Err(Error::Protocol(_))));
}

/// A name lookup that finds nothing, without asking a real DNS server.
struct NoSuchName;

impl reqwest::dns::Resolve for NoSuchName {
    fn resolve(&self, _: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async { Err(std::io::Error::other("no such host").into()) })
    }
}

/// A request that never gets an answer says what happened in plain words, not reqwest's
/// "error sending request": refused, dropped, out of time, or no such name.
#[tokio::test]
async fn a_failed_request_says_what_happened() {
    use tokio::net::TcpListener;

    let listen = || async { TcpListener::bind("127.0.0.1:0").await.unwrap() };
    let url = |l: &TcpListener| format!("http://{}/", l.local_addr().unwrap());
    let http = http_client(&Trust::WebPki).unwrap();
    // Windows tries a refused connection again for 2 s before it says so.
    let http = http.timeout(Duration::from_secs(if cfg!(windows) { 4 } else { 1 }));
    let http = http.dns_resolver(Arc::new(NoSuchName)).build().unwrap();
    let shown = |to: String| {
        let http = http.clone();
        async move { error(http.get(to).send().await.unwrap_err()).user_message() }
    };

    let unknown = "http://baud-test.invalid/".to_owned();
    assert_eq!(shown(unknown).await, "The server's name couldn't be found.");

    let closed = url(&listen().await);
    assert_eq!(shown(closed).await, "The server refused the connection.");

    let dropping = listen().await;
    let dropped = url(&dropping);
    tokio::spawn(async move {
        while let Ok((socket, _)) = dropping.accept().await {
            drop(socket);
        }
    });
    assert_eq!(shown(dropped).await, "The connection was dropped.");

    // Connected (the OS accepts for it), but nothing ever answers.
    let silent = listen().await;
    assert_eq!(shown(url(&silent)).await, "The connection timed out.");
}

/// A certificate the OS doesn't trust is reported as one, and like every transport
/// error it names neither the URL nor what the URL carries (console and upload links hold
/// tickets).
#[tokio::test]
async fn a_tls_error_names_no_url_or_secret() {
    let server = tls_server(|_| Resp::new(200, ""));
    let url = server.url.join("transfer/x?ticket=cst-SECRET").unwrap();
    let http = http_client(&Trust::WebPki).unwrap().build().unwrap();
    let err = error(http.get(url.clone()).send().await.unwrap_err());
    assert!(matches!(err, Error::Tls(_)), "{err:?}");
    let shown = format!("{err} {err:?}");
    let port = url.port().unwrap().to_string();
    assert!(
        !shown.contains("SECRET") && !shown.contains(&port),
        "{shown}"
    );
}

/// The peer identifies the socket that served each request.
#[tokio::test]
async fn an_idle_connection_is_not_reused() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
    let server = tokio::spawn(async move {
        for id in 0..=u32::MAX {
            let (socket, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let mut socket = BufReader::new(socket);
                loop {
                    let mut line = String::new();
                    loop {
                        line.clear();
                        match socket.read_line(&mut line).await {
                            Ok(0) | Err(_) => return,
                            Ok(_) if line == "\r\n" => break,
                            Ok(_) => {}
                        }
                    }
                    let body = id.to_string();
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    if socket.get_mut().write_all(reply.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    let http = http_client(&Trust::WebPki).unwrap().build().unwrap();
    let socket = || async {
        http.get(url.clone())
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
    };
    let first = socket().await;
    assert_eq!(socket().await, first, "the socket is reusable while fresh");

    tokio::time::pause();
    tokio::time::advance(Duration::from_millis(4500)).await;
    tokio::time::resume();
    assert_ne!(socket().await, first, "the idle socket was retired");
    server.abort();
}

/// A cell signed in once, as generation 1, and a login that counts its calls.
async fn signed_in() -> (SessionCell<String>, AtomicUsize) {
    let cell = SessionCell::default();
    cell.get(|| async { Ok("s1".to_owned()) }).await.unwrap();
    (cell, AtomicUsize::new(0))
}

async fn login(n: &AtomicUsize) -> Result<String> {
    tokio::task::yield_now().await;
    Ok(format!("s{}", n.fetch_add(1, SeqCst) + 2))
}

/// Requests that all saw generation 1 end sign in once between them.
#[tokio::test(flavor = "multi_thread")]
async fn requests_that_lost_one_session_sign_in_once() {
    let (cell, logins) = signed_in().await;
    let relogin = || cell.relogin(1, || login(&logins));
    let (a, b) = tokio::join!(relogin(), relogin());
    assert_eq!(logins.load(SeqCst), 1);
    assert_eq!(a.unwrap(), ("s2".to_owned(), 2));
    assert_eq!(b.unwrap(), ("s2".to_owned(), 2));
    // A request that saw generation 2 end signs in again.
    assert_eq!(cell.relogin(2, || login(&logins)).await.unwrap().1, 3);
}

#[tokio::test]
async fn a_refused_login_is_final() {
    let (cell, logins) = signed_in().await;
    let refused = cell.relogin(1, || async { Err(AuthError::InvalidCredentials.into()) });
    assert!(refused.await.is_err());
    for _ in 0..2 {
        let again = cell.relogin(1, || login(&logins)).await;
        assert!(matches!(
            again,
            Err(Error::Auth(AuthError::InvalidCredentials))
        ));
    }
    assert_eq!(logins.load(SeqCst), 0);
    // A transport failure may be tried again.
    let (cell, _) = signed_in().await;
    let down = cell.relogin(1, || async { Err(Error::Network("down".into())) });
    assert!(down.await.is_err() && cell.current().unwrap().is_some());
}

#[tokio::test]
async fn nothing_signs_in_after_close() {
    let (cell, logins) = signed_in().await;
    assert_eq!(cell.close().await.as_deref(), Some("s1"));
    assert!(cell.is_closed() && cell.current().is_err());
    assert!(cell.relogin(1, || login(&logins)).await.is_err());
    assert!(cell.get(|| login(&logins)).await.is_err());
    assert_eq!(logins.load(SeqCst), 0);
    // A refusal afterwards changes nothing: it stays closed.
    cell.refuse(AuthError::InvalidCredentials);
    assert!(cell.is_closed());
    assert_eq!(cell.close().await, None);
}

/// Logout closes before it waits for a login in flight: the login's session goes to logout to
/// end, and a logout given up while waiting still keeps every later login out.
#[tokio::test]
async fn close_ends_a_login_that_finishes_meanwhile() {
    let cell = SessionCell::<String>::default();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let late = cell.relogin(0, || async {
        rx.await.unwrap();
        Ok("late".to_owned())
    });
    let close = cell.close();
    let (late, kept) = tokio::join!(late, async {
        tx.send(()).unwrap();
        close.await
    });
    assert!(late.is_err());
    assert_eq!(kept.as_deref(), Some("late"));

    let (cell, logins) = signed_in().await;
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let late = cell.relogin(1, || async {
        rx.await.unwrap();
        Err(AuthError::InvalidCredentials.into())
    });
    futures::pin_mut!(late);
    assert!(futures::poll!(&mut late).is_pending());
    {
        let close = cell.close();
        futures::pin_mut!(close);
        assert!(futures::poll!(close).is_pending());
    }
    tx.send(()).unwrap();
    assert!(matches!(late.await, Err(Error::Auth(AuthError::SignedOut))));
    assert!(cell.is_closed());
    assert!(cell.relogin(1, || login(&logins)).await.is_err());
    assert_eq!(cell.close().await.as_deref(), Some("s1"));
}
