//! Runs an [`RfbClient`] over a WebSocket on a tokio runtime.

use std::fmt;

use baud_core::ConsoleEndpoint;
use baud_core::tuning::{CONSOLE_PING_AFTER, RFB_CONNECT_TIMEOUT, RFB_INIT_TIMEOUT, RFB_SILENCE};
use futures::{Sink, SinkExt, StreamExt};
use secrecy::{ExposeSecret, SecretString};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;
use tokio::time::{Instant, interval_at, sleep_until, timeout};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{Connector, WebSocketStream, connect_async_tls_with_config};

use crate::RfbError;
use crate::client::{Dialect, RfbClient, RfbConfig, RfbEvent};
use crate::framebuffer::{Framebuffer, Rect};
use crate::input::{InputEvent, InputPolicy};

/// Where decoded output goes. Called on the connection's tokio task, so keep it short: copy
/// pixels and wake the UI, nothing more.
pub trait FrameSink: Send + 'static {
    /// The screen changed: one or more FramebufferUpdates finished, none half-applied. `damage`
    /// is where, clipped to the screen; after a resize it is the whole screen.
    fn frame(&mut self, fb: &Framebuffer, damage: &[Rect]);
    fn event(&mut self, event: RfbEvent);
    /// Clipboard text was written to the socket. The guest doesn't confirm delivery.
    fn clipboard_sent(&mut self) {}
    /// The connection is over; nothing is called after this.
    fn disconnected(&mut self, reason: &DisconnectReason);
    /// Bytes of RFB payload that arrived from or left for the server (WebSocket framing not
    /// counted), for connection statistics.
    fn traffic(&mut self, _received: usize, _sent: usize) {}
}

/// Why a connection ended. Never contains the URL or ticket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DisconnectReason {
    /// We closed it ([`Connection::close`] or drop).
    Closed,
    /// The server closed the WebSocket (VMware: `vmware internal error 05` and friends).
    Server {
        code: Option<u16>,
        reason: String,
    },
    Connect(String),
    Timeout(String),
    Protocol(RfbError),
    Transport(String),
}

impl fmt::Display for DisconnectReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DisconnectReason::Closed => write!(f, "Closed"),
            // A normal close with no reason is how VMware's MKS ends a console when the VM's
            // process goes away (power off, suspend); say so instead of an opaque code.
            DisconnectReason::Server {
                code: Some(1000),
                reason,
            } if reason.is_empty() => write!(f, "The VM may have been powered off or suspended"),
            DisconnectReason::Server { code, reason } if reason.is_empty() => match code {
                Some(c) => write!(f, "The server closed the connection (code {c})"),
                None => write!(f, "The server closed the connection"),
            },
            DisconnectReason::Server { reason, .. } => {
                write!(f, "The server closed the connection. {reason}")
            }
            DisconnectReason::Connect(e) => write!(f, "Couldn't connect. {e}"),
            DisconnectReason::Timeout(e) => write!(f, "Timed out. {e}"),
            DisconnectReason::Protocol(RfbError::Auth(why)) => {
                write!(f, "The console refused the sign-in. {why}")
            }
            // As likely baud's own decoder as the server: the detail goes to the log
            // ([`Connection::spawn`]).
            DisconnectReason::Protocol(_) => write!(f, "The console sent data baud can't read."),
            DisconnectReason::Transport(e) => write!(f, "The connection failed. {e}"),
        }
    }
}

enum Cmd {
    Input(InputEvent),
    GuestSize(u16, u16),
    Clipboard(String),
    Close,
}

/// A running console connection. Dropping it closes the connection.
pub struct Connection {
    tx: mpsc::UnboundedSender<Cmd>,
}

impl Connection {
    /// Connects to `endpoint` on `rt` and streams into `sink` until closed. The server's
    /// certificate is checked as the endpoint says ([`ConsoleEndpoint::tls`]).
    pub fn spawn(
        rt: &tokio::runtime::Handle,
        endpoint: ConsoleEndpoint,
        input: InputPolicy,
        mut sink: impl FrameSink,
    ) -> Connection {
        let (tx, rx) = mpsc::unbounded_channel();
        rt.spawn(async move {
            let reason = run(endpoint, input, &mut sink, rx).await;
            if let DisconnectReason::Protocol(e) = &reason {
                tracing::warn!(error = %e, "the console ended on a protocol error");
            }
            sink.disconnected(&reason);
        });
        Connection { tx }
    }

    /// Sends input, subject to the connection's [`InputPolicy`].
    pub fn input(&self, ev: InputEvent) {
        let _ = self.tx.send(Cmd::Input(ev));
    }

    /// Asks the guest to change its resolution: see [`RfbClient::request_guest_size`].
    pub fn request_guest_size(&self, width: u16, height: u16) {
        let _ = self.tx.send(Cmd::GuestSize(width, height));
    }

    /// Queues clipboard text for the connection. Returns `false` if the queue is closed,
    /// the text is empty or it exceeds [`crate::MAX_CLIPBOARD_BYTES`].
    /// [`RfbClient::set_clipboard`] can still reject a queued message.
    pub fn set_clipboard(&self, text: &str) -> bool {
        !text.is_empty()
            && text.len() <= crate::limits::TEXT_BYTES
            && self.tx.send(Cmd::Clipboard(text.to_owned())).is_ok()
    }

    pub fn close(&self) {
        let _ = self.tx.send(Cmd::Close);
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.close();
    }
}

struct Target {
    url: SecretString,
    dialect: Dialect,
    password: Option<SecretString>,
    headers: Vec<(String, SecretString)>,
}

fn target(endpoint: ConsoleEndpoint) -> Result<Target, DisconnectReason> {
    match endpoint {
        ConsoleEndpoint::VmwareMks { url, .. } => Ok(Target {
            url,
            dialect: Dialect::Vmware,
            password: None,
            headers: Vec::new(),
        }),
        ConsoleEndpoint::Vnc {
            url,
            password,
            headers,
            ..
        } => Ok(Target {
            url,
            dialect: Dialect::Qemu,
            password,
            headers,
        }),
    }
}

/// Removes the URL (and the ticket inside it) from an error message.
fn scrub(msg: String, url: &str) -> String {
    let mut m = msg.replace(url, "<console url>");
    // The path holds the ticket (which may itself contain '/'): hide the whole path and each
    // longer piece of it, in case a library printed only part.
    let path = url
        .split_once("://")
        .and_then(|(_, r)| r.split_once('/'))
        .map_or("", |(_, p)| p);
    let mut pieces: Vec<&str> = vec![path];
    pieces.extend(path.split(['/', ';', '?', '&', '=']));
    pieces.sort_by_key(|p| std::cmp::Reverse(p.len()));
    for p in pieces.into_iter().filter(|p| p.len() > 8) {
        m = m.replace(p, "<ticket>");
    }
    m
}

/// The WebSocket `Origin` a browser would send for this URL: `https://host[:port]`.
fn origin(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("wss://")
        .map(|r| ("https", r))
        .or_else(|| url.strip_prefix("ws://").map(|r| ("http", r)))?;
    let host = rest.1.split('/').next()?;
    Some(format!("{}://{host}", rest.0))
}

async fn run(
    endpoint: ConsoleEndpoint,
    input: InputPolicy,
    sink: &mut impl FrameSink,
    mut cmds: mpsc::UnboundedReceiver<Cmd>,
) -> DisconnectReason {
    let tls = match baud_net::rustls_config(endpoint.tls()) {
        Ok(c) => std::sync::Arc::new(c),
        Err(e) => return DisconnectReason::Connect(e.to_string()),
    };
    let t = match target(endpoint) {
        Ok(t) => t,
        Err(e) => return e,
    };
    let url = t.url.expose_secret();
    let mut req = match url.into_client_request() {
        Ok(r) => r,
        Err(e) => return DisconnectReason::Connect(scrub(e.to_string(), url)),
    };
    let h = req.headers_mut();
    h.insert("Sec-WebSocket-Protocol", HeaderValue::from_static("binary"));
    if let Some(o) = origin(url).and_then(|o| HeaderValue::from_str(&o).ok()) {
        h.insert("Origin", o);
    }
    for (k, v) in &t.headers {
        match (
            k.parse::<tokio_tungstenite::tungstenite::http::HeaderName>(),
            HeaderValue::from_str(v.expose_secret()),
        ) {
            (Ok(k), Ok(mut v)) => {
                v.set_sensitive(true);
                h.insert(k, v);
            }
            _ => return DisconnectReason::Connect(format!("invalid header {k}")),
        }
    }
    let connect = connect_async_tls_with_config(req, None, true, Some(Connector::Rustls(tls)));
    let upgrade = timeout(RFB_CONNECT_TIMEOUT, connect);
    tokio::pin!(upgrade);
    let mut client = RfbClient::new(RfbConfig {
        dialect: t.dialect,
        password: t.password,
        input,
    });
    // A close ends the connect at once, before the upgrade completes (on Cloud Director that
    // would spend the ticket on a console nobody sees).
    let ws = loop {
        tokio::select! {
            r = &mut upgrade => break r,
            cmd = cmds.recv() => if matches!(apply(&mut client, cmd), Applied::Close) {
                return DisconnectReason::Closed;
            },
        }
    };
    let ws = match ws {
        Ok(Ok((ws, _))) => ws,
        Ok(Err(e)) => {
            let why = baud_net::tls_message(&e).unwrap_or_else(|| scrub(e.to_string(), url));
            return DisconnectReason::Connect(why);
        }
        Err(_) => {
            return DisconnectReason::Timeout(format!(
                "connecting took over {RFB_CONNECT_TIMEOUT:?}"
            ));
        }
    };
    serve(ws, client, sink, cmds, url).await
}

enum Applied {
    Continue,
    Clipboard,
    Close,
}

fn apply(client: &mut RfbClient, cmd: Option<Cmd>) -> Applied {
    match cmd {
        Some(Cmd::Input(ev)) => {
            client.input(ev);
        }
        Some(Cmd::GuestSize(w, h)) => {
            client.request_guest_size(w, h);
        }
        Some(Cmd::Clipboard(text)) => {
            if client.set_clipboard(&text) {
                return Applied::Clipboard;
            }
        }
        Some(Cmd::Close) | None => return Applied::Close,
    }
    Applied::Continue
}

async fn close_socket(tx: &mut (impl Sink<Message, Error = WsError> + Unpin)) {
    if let Err(e) = tx.send(Message::Close(None)).await
        && !matches!(e, WsError::ConnectionClosed | WsError::AlreadyClosed)
    {
        tracing::warn!("console WebSocket close failed");
    }
}

/// Runs `client` over the upgraded WebSocket until either side ends it.
async fn serve<S: AsyncRead + AsyncWrite + Unpin>(
    ws: WebSocketStream<S>,
    mut client: RfbClient,
    sink: &mut impl FrameSink,
    mut cmds: mpsc::UnboundedReceiver<Cmd>,
    url: &str,
) -> DisconnectReason {
    let (mut tx, mut rx) = ws.split();
    let init_deadline = Instant::now() + RFB_INIT_TIMEOUT;
    // Any message counts as hearing from the server, pongs included.
    let mut heard = Instant::now();
    let mut idle = interval_at(heard + CONSOLE_PING_AFTER, CONSOLE_PING_AFTER);

    loop {
        let mut clipboard = false;
        tokio::select! {
            cmd = cmds.recv() => match apply(&mut client, cmd) {
                Applied::Close => {
                    close_socket(&mut tx).await;
                    return DisconnectReason::Closed;
                }
                Applied::Clipboard => clipboard = true,
                Applied::Continue => {}
            },
            msg = rx.next() => {
                heard = Instant::now();
                idle.reset();
                let bytes = match msg {
                    Some(Ok(Message::Binary(b))) => b,
                    Some(Ok(Message::Text(t))) => t.into(),
                    Some(Ok(Message::Close(f))) => {
                        let (code, reason) = f.map(|f| (Some(u16::from(f.code)), f.reason.to_string())).unwrap_or((None, String::new()));
                        return DisconnectReason::Server { code, reason };
                    }
                    Some(Ok(_)) => {
                        // Ping: tungstenite queued the pong; flushing sends it. Or a pong.
                        if let Err(e) = tx.flush().await {
                            return DisconnectReason::Transport(scrub(e.to_string(), url));
                        }
                        continue;
                    }
                    Some(Err(e)) => return DisconnectReason::Transport(scrub(e.to_string(), url)),
                    None => return DisconnectReason::Server { code: None, reason: String::new() },
                };
                sink.traffic(bytes.len(), 0);
                if let Err(e) = client.receive(&bytes) {
                    return DisconnectReason::Protocol(e);
                }
                while let Some(ev) = client.poll_event() {
                    sink.event(ev);
                }
                if let Some(damage) = client.take_frame() {
                    sink.frame(client.framebuffer(), &damage);
                }
            },
            _ = idle.tick() => {
                if heard.elapsed() >= RFB_SILENCE {
                    let why = format!("no data from the server for {RFB_SILENCE:?}");
                    return DisconnectReason::Timeout(why);
                }
                // ESXi's MKS closes on a Ping (code 1000), so VMware gets a 1x1 screen request.
                if !client.keepalive()
                    && let Err(e) = tx.send(Message::Ping(Default::default())).await
                {
                    return DisconnectReason::Transport(scrub(e.to_string(), url));
                }
            },
            _ = sleep_until(init_deadline), if !client.is_ready() => {
                close_socket(&mut tx).await;
                let why = format!("no ServerInit within {RFB_INIT_TIMEOUT:?}");
                return DisconnectReason::Timeout(why);
            }
        }
        let mut sent = 0;
        while let Some(m) = client.poll_transmit() {
            sent += m.len();
            if let Err(e) = tx.feed(Message::binary(m)).await {
                return DisconnectReason::Transport(scrub(e.to_string(), url));
            }
        }
        if sent > 0 {
            sink.traffic(0, sent);
            if let Err(e) = tx.flush().await {
                return DisconnectReason::Transport(scrub(e.to_string(), url));
            }
            if clipboard {
                sink.clipboard_sent();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc as std_mpsc;
    use std::time::Duration;

    use baud_core::Trust;
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::protocol::Role;

    use super::*;
    use crate::client::tests::{rect, server_init};

    const WAIT: Duration = Duration::from_secs(30);

    /// What a connection handed its sink, in order.
    #[derive(Debug, PartialEq)]
    enum Out {
        Frame(Vec<u8>),
        Event(RfbEvent),
        Ended(DisconnectReason),
    }

    struct Sink(std_mpsc::Sender<Out>);

    impl FrameSink for Sink {
        fn frame(&mut self, fb: &Framebuffer, _: &[Rect]) {
            let _ = self.0.send(Out::Frame(fb.rgba().to_vec()));
        }
        fn event(&mut self, ev: RfbEvent) {
            let _ = self.0.send(Out::Event(ev));
        }
        fn disconnected(&mut self, reason: &DisconnectReason) {
            let _ = self.0.send(Out::Ended(reason.clone()));
        }
    }

    /// A raw rectangle with every byte `b`.
    fn raw_rect(x: u16, y: u16, w: u16, h: u16, b: u8) -> Vec<u8> {
        let mut m = rect(x, y, w, h, 0);
        m.extend(std::iter::repeat_n(b, w as usize * h as usize * 4));
        m
    }

    /// The server's side of RFB 3.8 with security None and a `w` × `h` screen, through the
    /// client's SetPixelFormat, SetEncodings and first update request.
    async fn handshake<S: AsyncRead + AsyncWrite + Unpin>(
        ws: &mut WebSocketStream<S>,
        w: u16,
        h: u16,
    ) -> Option<()> {
        for reply in [b"RFB 003.008\n".to_vec(), vec![1, 1], vec![0, 0, 0, 0]] {
            ws.send(Message::binary(reply)).await.ok()?;
            ws.next().await?.ok()?;
        }
        ws.send(Message::binary(server_init(w, h, "x")))
            .await
            .ok()?;
        for _ in 0..3 {
            ws.next().await?.ok()?;
        }
        Some(())
    }

    type Server = WebSocketStream<tokio::io::DuplexStream>;

    /// A QEMU-dialect console over an in-memory WebSocket: the server's end, the session, and
    /// what reached the sink.
    async fn session() -> (
        Server,
        tokio::task::JoinHandle<DisconnectReason>,
        std_mpsc::Receiver<Out>,
    ) {
        session_with(Dialect::Qemu).await
    }

    async fn session_with(
        dialect: Dialect,
    ) -> (
        Server,
        tokio::task::JoinHandle<DisconnectReason>,
        std_mpsc::Receiver<Out>,
    ) {
        let (ours, theirs) = tokio::io::duplex(1 << 16);
        let ws = WebSocketStream::from_raw_socket(ours, Role::Client, None).await;
        let server = WebSocketStream::from_raw_socket(theirs, Role::Server, None).await;
        let (out, seen) = std_mpsc::channel();
        let (keep, cmds) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            let _keep = keep;
            let client = RfbClient::new(RfbConfig::new(dialect));
            serve(ws, client, &mut Sink(out), cmds, "ws://test/").await
        });
        (server, task, seen)
    }

    /// A server that goes quiet without closing (a sleeping laptop, a NAT timeout, a hung
    /// proxy) is noticed: a ping goes out after 5 s of silence, and 15 s ends the console.
    #[tokio::test(start_paused = true)]
    async fn a_silent_server_ends_the_console_after_15_s() {
        let (mut server, task, _) = session().await;
        handshake(&mut server, 8, 8).await.unwrap();
        let start = Instant::now();
        // Nothing more: no data, and the pings go unanswered.
        let reason = timeout(Duration::from_secs(60), task).await;
        assert_eq!(
            reason.ok().map(Result::unwrap),
            Some(DisconnectReason::Timeout(
                "no data from the server for 15s".into()
            ))
        );
        assert_eq!(start.elapsed(), Duration::from_secs(15));
        assert!(
            server
                .next()
                .await
                .is_some_and(|m| m.is_ok_and(|m| m.is_ping()))
        );
    }

    /// ESXi's MKS closes on a WebSocket Ping (code 1000), so a quiet VMware server is asked for
    /// one pixel instead; it still ends the console after 15 s of silence.
    #[tokio::test(start_paused = true)]
    async fn a_quiet_vmware_server_is_asked_for_a_pixel_and_never_pinged() {
        let (mut server, task, _) = session_with(Dialect::Vmware).await;
        handshake(&mut server, 8, 8).await.unwrap();
        let mut asked = Vec::new();
        let mut task = task;
        let reason = timeout(Duration::from_secs(60), async {
            loop {
                tokio::select! {
                    r = &mut task => break r.unwrap(),
                    m = server.next() => if let Some(Ok(m)) = m {
                        asked.push(m);
                    },
                }
            }
        })
        .await;
        assert_eq!(
            reason.ok(),
            Some(DisconnectReason::Timeout(
                "no data from the server for 15s".into()
            ))
        );
        assert!(!asked.is_empty());
        assert!(
            asked
                .iter()
                .all(|m| m.is_binary()
                    && m.clone().into_data()[..] == [3, 0, 0, 0, 0, 0, 0, 1, 0, 1]),
            "{asked:?}"
        );
    }

    /// An idle server that answers the pings (QEMU on a still screen) stays: pongs count.
    #[tokio::test(start_paused = true)]
    async fn a_quiet_server_that_answers_pings_stays_connected() {
        let (mut server, task, _) = session().await;
        handshake(&mut server, 8, 8).await.unwrap();
        // Reading is what answers them.
        tokio::spawn(async move { while let Some(Ok(_)) = server.next().await {} });
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert!(!task.is_finished());
    }

    /// One FramebufferUpdate split over three WebSocket messages (Proxmox's proxy relays TCP
    /// reads as they come) publishes one frame, and never a half-drawn one.
    #[tokio::test]
    async fn an_update_split_across_messages_publishes_one_whole_frame() {
        let (mut server, _task, seen) = session().await;
        handshake(&mut server, 4, 2).await.unwrap();
        let mut u = vec![0, 0, 0, 2];
        u.extend(raw_rect(0, 0, 4, 1, 0x11));
        u.extend(raw_rect(0, 1, 4, 1, 0x22));
        // Cut inside the second rectangle: the first message holds one rectangle and a bit.
        let (a, b) = (4 + 12 + 16 + 5, 4 + 12 + 16 + 15);
        for part in [&u[..a], &u[a..b], &u[b..]] {
            server.send(Message::binary(part.to_vec())).await.unwrap();
        }
        // The next update request goes out once the frame is published.
        server.next().await.unwrap().unwrap();
        let rows: Vec<(u8, u8)> = seen
            .try_iter()
            .filter_map(|o| match o {
                Out::Frame(px) => Some((px[0], px[16])),
                _ => None,
            })
            .collect();
        assert_eq!(rows, [(0x11, 0x22)], "red of each row, per frame");
    }

    fn endpoint(port: u16) -> ConsoleEndpoint {
        ConsoleEndpoint::Vnc {
            url: format!("ws://127.0.0.1:{port}/").into(),
            password: None,
            headers: Vec::new(),
            tls: Trust::WebPki,
        }
    }

    /// Closing a console while it connects ends it at once, before the upgrade completes (on
    /// Cloud Director that would spend the ticket on a console nobody sees).
    #[test]
    fn closing_while_connecting_ends_at_once() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let listener = rt.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (asked, asked_rx) = std_mpsc::channel();
        let (gone, gone_rx) = std_mpsc::channel();
        // A proxy that reads the upgrade request and never answers it.
        rt.spawn(async move {
            let (mut tcp, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            while tcp.read(&mut buf).await.is_ok_and(|n| n > 0) {
                let _ = asked.send(());
            }
            let _ = gone.send(());
        });
        let (out, seen) = std_mpsc::channel();
        let conn = Connection::spawn(rt.handle(), endpoint(port), InputPolicy::Full, Sink(out));
        asked_rx.recv_timeout(WAIT).expect("the upgrade request");
        conn.close();
        assert_eq!(
            seen.recv_timeout(WAIT),
            Ok(Out::Ended(DisconnectReason::Closed))
        );
        gone_rx.recv_timeout(WAIT).expect("the client hung up");
    }

    /// A `wss://` console trusts only what baud-net gives it: another pin is refused, in words,
    /// before the upgrade request; the right one reaches it.
    #[test]
    fn a_wss_console_trusts_only_its_pin() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = baud_net::testing::tls_server(|_| baud_net::testing::Resp::new(403, ""));
        let url = format!("wss://127.0.0.1:{}/", server.url.port().unwrap());
        let end = |pin: &str| {
            let at = ConsoleEndpoint::Vnc {
                url: url.clone().into(),
                password: None,
                headers: Vec::new(),
                tls: Trust::PinSha256(pin.into()),
            };
            let (out, seen) = std_mpsc::channel();
            let _conn = Connection::spawn(rt.handle(), at, InputPolicy::Full, Sink(out));
            seen.recv_timeout(WAIT)
        };
        let other = end(&"00".repeat(32));
        let changed = matches!(&other, Ok(Out::Ended(DisconnectReason::Connect(e)))
            if e.contains("certificate changed"));
        assert!(changed, "{other:?}");
        assert_eq!(server.requests(), 0);
        let pinned = end(baud_net::testing::CERT_SHA256);
        let refused =
            matches!(&pinned, Ok(Out::Ended(DisconnectReason::Connect(e))) if e.contains("403"));
        assert!(refused, "{pinned:?}");
        assert_eq!(server.requests(), 1);
    }

    #[test]
    fn scrub_hides_url_and_ticket() {
        let url = "wss://h.example/443;SECRET/TICKET+abc";
        let m = scrub(format!("failed on {url} and TICKET+abc"), url);
        assert!(!m.contains("SECRET"), "{m}");
        assert!(!m.contains("TICKET+abc"), "{m}");
    }

    /// A stream baud can't read ends in one line, whatever went wrong (the log has it); a
    /// refused sign-in keeps the server's reason.
    #[test]
    fn an_unreadable_stream_ends_in_one_line() {
        let ended = |e| DisconnectReason::Protocol(e).to_string();
        let plain = "The console sent data baud can't read.";
        assert_eq!(ended(RfbError::Decode("zlib: bad header".into())), plain);
        assert_eq!(
            ended(RfbError::Unsupported("security type 30".into())),
            plain
        );
        assert_eq!(
            ended(RfbError::Auth("Too many security failures".into())),
            "The console refused the sign-in. Too many security failures"
        );
    }
}
