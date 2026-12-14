//! A tiny VNC server on localhost, for the headless console scene and the console pane's
//! tests: plain RFB 3.8 over an unencrypted WebSocket, no authentication, raw encoding. It
//! paints a dark gradient once with a white square pointer shape (for captures that draw the
//! guest's pointer), then moves a small square about 30 times a second so the status bar has
//! live numbers, or it shows a still screen a test drew; and it records the keys and pointer
//! moves it receives. A client that advertises ExtendedDesktopSize can resize it with
//! SetDesktopSize, as a guest with a resizable display allows. Never reachable from outside
//! this machine.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use baud_core::{ConsoleEndpoint, Trust};
use futures::{SinkExt, StreamExt};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::http::HeaderValue;

/// Messages the fake server received from the client, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Received {
    Key {
        keysym: u32,
        down: bool,
    },
    Pointer {
        x: u16,
        y: u16,
        buttons: u8,
    },
    /// SetDesktopSize.
    DesktopSize {
        width: u16,
        height: u16,
    },
    /// Clipboard text sent by the client.
    Clipboard {
        text: String,
    },
}

/// What the serving loop has to answer.
enum Control {
    /// The client advertised ExtendedDesktopSize.
    ExtendedDesktopSize,
    Resize(u16, u16),
}

/// The client's input, as the server saw it, and how many connections it accepted.
#[derive(Default)]
pub struct Recorder {
    events: Mutex<Vec<Received>>,
    connections: AtomicUsize,
    disconnects: AtomicUsize,
    /// The largest size the "guest" takes, as video memory caps a VMware guest's.
    cap: Mutex<Option<(u16, u16)>>,
    cut: std::sync::OnceLock<tokio::sync::mpsc::UnboundedSender<String>>,
}

#[cfg_attr(not(test), allow(dead_code))]
impl Recorder {
    pub fn send_clipboard(&self, text: &str) {
        self.cut.get().unwrap().send(text.to_owned()).unwrap();
    }

    pub fn events(&self) -> Vec<Received> {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    pub fn disconnects(&self) -> usize {
        self.disconnects.load(Ordering::SeqCst)
    }

    pub fn cap_size(&self, width: u16, height: u16) {
        *self.cap.lock().unwrap_or_else(|e| e.into_inner()) = Some((width, height));
    }

    fn fits(&self, width: u16, height: u16) -> bool {
        self.cap
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none_or(|(w, h)| width <= w && height <= h)
    }

    /// Reads whole client messages off the front of `buf`, keeping a partial one for later.
    fn take(&self, buf: &mut Vec<u8>) -> Vec<Control> {
        let mut out = Vec::new();
        loop {
            let need = match buf.first() {
                None => return out,
                Some(0) => 20,
                Some(2) if buf.len() >= 4 => {
                    4 + 4 * usize::from(u16::from_be_bytes([buf[2], buf[3]]))
                }
                Some(3) => 10,
                Some(4) => 8,
                Some(5) => 6,
                Some(6) if buf.len() >= 8 => {
                    8 + u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]) as usize
                }
                Some(251) if buf.len() >= 8 => 8 + 16 * usize::from(buf[6]),
                Some(2 | 6 | 251) => return out,
                // Anything else (QEMU or VMware extensions) is never sent to a plain RFB server.
                Some(_) => {
                    buf.clear();
                    return out;
                }
            };
            if buf.len() < need {
                return out;
            }
            let m: Vec<u8> = buf.drain(..need).collect();
            let event = match m[0] {
                4 => Some(Received::Key {
                    keysym: u32::from_be_bytes([m[4], m[5], m[6], m[7]]),
                    down: m[1] != 0,
                }),
                5 => Some(Received::Pointer {
                    x: u16::from_be_bytes([m[2], m[3]]),
                    y: u16::from_be_bytes([m[4], m[5]]),
                    buttons: m[1],
                }),
                2 if m[4..]
                    .chunks(4)
                    .any(|e| i32::from_be_bytes([e[0], e[1], e[2], e[3]]) == -308) =>
                {
                    out.push(Control::ExtendedDesktopSize);
                    None
                }
                251 => {
                    let (width, height) = (
                        u16::from_be_bytes([m[2], m[3]]),
                        u16::from_be_bytes([m[4], m[5]]),
                    );
                    out.push(Control::Resize(width, height));
                    Some(Received::DesktopSize { width, height })
                }
                6 => Some(Received::Clipboard {
                    text: String::from_utf8_lossy(&m[8..]).into_owned(),
                }),
                _ => None,
            };
            if let Some(e) = event {
                self.events
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(e);
            }
        }
    }
}

struct TrackDisconnect<'a>(&'a Recorder);

impl Drop for TrackDisconnect<'_> {
    fn drop(&mut self) {
        self.0.disconnects.fetch_add(1, Ordering::SeqCst);
    }
}

/// Starts a fake console and records client messages. It accepts only one connection
/// so tests can detect unexpected reconnects.
pub fn serve_recorded(
    rt: &tokio::runtime::Handle,
    width: u16,
    height: u16,
) -> (ConsoleEndpoint, Arc<Recorder>) {
    serve_screen(rt, width, height, None)
}

/// `endpoint`'s console behind TLS with baud-net's test certificate, on a port of its own: the
/// `wss://127.0.0.1:<port>/` a Cloud Director `vmrc://` link names (its SHA-1 is `CERT_SHA1`).
/// It takes one connection, as the console does.
#[cfg(test)]
pub fn over_tls(rt: &tokio::runtime::Handle, endpoint: &ConsoleEndpoint) -> String {
    use secrecy::ExposeSecret;
    let ConsoleEndpoint::Vnc { url, .. } = endpoint else {
        panic!("a fake console's endpoint");
    };
    let plain = url.expose_secret();
    let plain = plain
        .trim_start_matches("ws://")
        .trim_end_matches('/')
        .to_owned();
    let listener = rt
        .block_on(TcpListener::bind("127.0.0.1:0"))
        .expect("bind localhost");
    let port = listener.local_addr().expect("local address").port();
    let tls = Arc::new(baud_net::testing::server_config());
    let tls = tokio_rustls::TlsAcceptor::from(tls);
    rt.spawn(async move {
        let Ok((tcp, _)) = listener.accept().await else {
            return;
        };
        let Ok(mut tls) = tls.accept(tcp).await else {
            return;
        };
        let Ok(mut console) = tokio::net::TcpStream::connect(plain).await else {
            return;
        };
        let _ = tokio::io::copy_bidirectional(&mut tls, &mut console).await;
    });
    format!("wss://127.0.0.1:{port}/")
}

/// [`serve_recorded`] showing `screen` and nothing moving: a guest whose screen a test knows.
#[cfg(test)]
pub fn serve_still(
    rt: &tokio::runtime::Handle,
    screen: image::RgbImage,
) -> (ConsoleEndpoint, Arc<Recorder>) {
    let (w, h) = (screen.width() as u16, screen.height() as u16);
    serve_screen(rt, w, h, Some(Arc::new(screen)))
}

fn serve_screen(
    rt: &tokio::runtime::Handle,
    width: u16,
    height: u16,
    still: Option<Arc<image::RgbImage>>,
) -> (ConsoleEndpoint, Arc<Recorder>) {
    let moves = still.is_none();
    let paint = move |x: u16, y: u16| match still.as_deref() {
        Some(i) if u32::from(x) < i.width() && u32::from(y) < i.height() => {
            i.get_pixel(x.into(), y.into()).0
        }
        _ => gradient(x, y),
    };
    let listener = rt
        .block_on(TcpListener::bind("127.0.0.1:0"))
        .expect("bind localhost");
    let port = listener.local_addr().expect("local address").port();
    let recorder = Arc::new(Recorder::default());
    let rec = recorder.clone();
    let (cut_tx, mut cut_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    recorder.cut.set(cut_tx).unwrap();
    rt.spawn(async move {
        let Ok((tcp, _)) = listener.accept().await else { return };
        drop(listener);
        rec.connections.fetch_add(1, Ordering::SeqCst);
        let _connection = TrackDisconnect(&rec);
        // The client asks for the `binary` subprotocol, as browsers' noVNC does.
        let agree = |_: &Request, mut resp: Response| {
            resp.headers_mut().insert("Sec-WebSocket-Protocol", HeaderValue::from_static("binary"));
            Ok(resp)
        };
        let Ok(ws) = tokio_tungstenite::accept_hdr_async(tcp, agree).await else { return };
        let (mut tx, mut rx) = ws.split();
        let send = |m: Vec<u8>| Message::binary(m);
        // Version, then one security type (None), then the result, each after the client's reply.
        for reply in [b"RFB 003.008\n".to_vec(), vec![1, 1], vec![0, 0, 0, 0]] {
            if tx.send(send(reply)).await.is_err() || rx.next().await.is_none() {
                return;
            }
        }
        if tx.send(send(server_init(width, height))).await.is_err() {
            return;
        }
        let (mut width, mut height) = (width, height);
        let (mut x, mut y, mut dx, mut dy) = (40u16, 40u16, 6i32, 4i32);
        if tx.send(send(update(&[rect(0, 0, width, height, &paint), cursor()]))).await.is_err() {
            return;
        }
        let mut every = tokio::time::interval(Duration::from_millis(33));
        let mut buf = Vec::new();
        loop {
            tokio::select! {
                msg = rx.next() => match msg {
                    Some(Ok(Message::Binary(b))) => {
                        buf.extend_from_slice(&b);
                        for c in rec.take(&mut buf) {
                            let reply = match c {
                                Control::ExtendedDesktopSize => update(&[desktop_size(0, width, height)]),
                                Control::Resize(w, h) if !rec.fits(w, h) => continue,
                                Control::Resize(w, h) => {
                                    (width, height) = (w.max(64), h.max(64));
                                    (x, y) = (x.min(width - 64), y.min(height - 64));
                                    update(&[desktop_size(1, width, height), rect(0, 0, width, height, &paint)])
                                }
                            };
                            if tx.send(send(reply)).await.is_err() {
                                return;
                            }
                        }
                    }
                    Some(Ok(_)) => {}
                    _ => return,
                },
                text = cut_rx.recv() => match text {
                    Some(text) if tx.send(send(cut_text(&text))).await.is_err() => return,
                    _ => {}
                },
                _ = every.tick(), if moves => {
                    const SIDE: u16 = 64;
                    // Repaint where the square was, then draw it where it goes.
                    let old = rect(x, y, SIDE, SIDE, |px, py| gradient(px + x, py + y));
                    let nx = (i32::from(x) + dx).clamp(0, i32::from(width - SIDE));
                    let ny = (i32::from(y) + dy).clamp(0, i32::from(height - SIDE));
                    if nx == 0 || nx == i32::from(width - SIDE) { dx = -dx; }
                    if ny == 0 || ny == i32::from(height - SIDE) { dy = -dy; }
                    (x, y) = (nx as u16, ny as u16);
                    let new = rect(x, y, SIDE, SIDE, |_, _| [0x4a, 0x9e, 0xff]);
                    // One update per tick, as a real server sends: one frame on the client.
                    if tx.send(send(update(&[old, new]))).await.is_err() {
                        return;
                    }
                }
            }
        }
    });
    let url = format!("ws://127.0.0.1:{port}/");
    (
        ConsoleEndpoint::Vnc {
            url: url.into(),
            password: None,
            headers: Vec::new(),
            tls: Trust::WebPki,
        },
        recorder,
    )
}

fn server_init(width: u16, height: u16) -> Vec<u8> {
    let name = b"baud test console";
    let mut m = Vec::new();
    m.extend(width.to_be_bytes());
    m.extend(height.to_be_bytes());
    // 32 bpp, depth 24, little endian, true colour, R<<16 G<<8 B: what the client asks for.
    m.extend([32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0]);
    m.extend((name.len() as u32).to_be_bytes());
    m.extend(name);
    m
}

/// Encodes guest clipboard text as a `ServerCutText` message.
fn cut_text(text: &str) -> Vec<u8> {
    let mut m = vec![3, 0, 0, 0];
    m.extend((text.len() as u32).to_be_bytes());
    m.extend_from_slice(text.as_bytes());
    m
}

/// A FramebufferUpdate carrying these rectangles.
fn update(rects: &[Vec<u8>]) -> Vec<u8> {
    let mut m = vec![0, 0];
    m.extend((rects.len() as u16).to_be_bytes());
    rects.iter().for_each(|r| m.extend(r));
    m
}

/// One raw-encoded rectangle painted by `rgb(x, y)`.
fn rect(x: u16, y: u16, w: u16, h: u16, rgb: impl Fn(u16, u16) -> [u8; 3]) -> Vec<u8> {
    let mut m = Vec::new();
    for v in [x, y, w, h] {
        m.extend(v.to_be_bytes());
    }
    m.extend(0i32.to_be_bytes());
    m.reserve(usize::from(w) * usize::from(h) * 4);
    for py in 0..h {
        for px in 0..w {
            let [r, g, b] = rgb(px, py);
            m.extend([b, g, r, 0]);
        }
    }
    m
}

/// An ExtendedDesktopSize rectangle for one screen: `reason` 0 is the server's own change, 1 the
/// answer to this client's request (which always succeeds here).
fn desktop_size(reason: u16, w: u16, h: u16) -> Vec<u8> {
    let mut m = Vec::new();
    for v in [reason, 0, w, h] {
        m.extend(v.to_be_bytes());
    }
    m.extend((-308i32).to_be_bytes());
    m.extend([1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    m.extend(w.to_be_bytes());
    m.extend(h.to_be_bytes());
    m.extend([0, 0, 0, 0]);
    m
}

/// A Cursor pseudo-rectangle: an opaque white 8 × 8 square, its hotspot at the top left.
fn cursor() -> Vec<u8> {
    let mut m = rect(0, 0, 8, 8, |_, _| [255; 3]);
    m[8..12].copy_from_slice(&(-239i32).to_be_bytes());
    m.extend([0xff; 8]);
    m
}

fn gradient(x: u16, y: u16) -> [u8; 3] {
    [
        16 + (x / 40) as u8,
        22 + (y / 40) as u8,
        40 + ((x + y) / 48) as u8,
    ]
}
