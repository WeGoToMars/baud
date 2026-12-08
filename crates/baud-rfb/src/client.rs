//! The sans-IO RFB state machine: feed it bytes with [`RfbClient::receive`], send what
//! [`RfbClient::poll_transmit`] gives, and read [`RfbClient::poll_event`] and the
//! [`Framebuffer`]. No sockets, no clocks, so recorded byte streams replay as tests.

use std::collections::VecDeque;
use std::sync::Arc;

use secrecy::{ExposeSecret, SecretString};

use crate::cursor::{Cursor, CursorShape};
use crate::enc;
use crate::framebuffer::{Framebuffer, Rect};
use crate::input::{InputEvent, InputPolicy, KeyInput, WINDOWS_KEYS};
use crate::limits::{PENDING_BYTES, TEXT_BYTES, check_limit, desktop_size};
use crate::reader::{Reader, Step, Stop};
use crate::tight::{Drawn, Tight};
use crate::{RfbError, vmware};

/// Which server family we talk to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dialect {
    /// QEMU's VNC server (Proxmox VE): RFB 3.3–3.8 plus the extended key event and LED state.
    Qemu,
    /// VMware MKS: Cloud Director's console proxy and vSphere's WebMKS.
    Vmware,
}

/// How to run one connection.
#[derive(Clone, Debug)]
pub struct RfbConfig {
    pub dialect: Dialect,
    /// For VNC Authentication (security type 2). Proxmox: the `vncproxy` ticket.
    pub password: Option<SecretString>,
    pub input: InputPolicy,
}

impl RfbConfig {
    pub fn new(dialect: Dialect) -> RfbConfig {
        RfbConfig {
            dialect,
            password: None,
            input: InputPolicy::ViewOnly,
        }
    }
}

/// What we advertise to QEMU. The cursor shape keeps the guest's pointer out of the frames;
/// only captures draw it.
const QEMU_ENCODINGS: &[i32] = &[
    enc::TIGHT,
    enc::TIGHT_PNG,
    enc::COPY_RECT,
    enc::RAW,
    enc::JPEG_QUALITY_8,
    enc::COMPRESS_LEVEL_6,
    enc::DESKTOP_SIZE,
    enc::EXT_DESKTOP_SIZE,
    enc::LAST_RECT,
    enc::CURSOR,
    enc::QEMU_EXT_KEY,
    enc::QEMU_LED_STATE,
];

/// Things that happen besides pixels changing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RfbEvent {
    Connected {
        width: u16,
        height: u16,
        name: String,
    },
    Resized {
        width: u16,
        height: u16,
    },
    /// Keyboard LED bits (VMware `WMVh`, QEMU LED state): Scroll 1, Num 2, Caps 4.
    Leds(u32),
    /// Whether the guest takes absolute pointer positions (VMware `WMVe` bit `0x02`, set when
    /// the guest runs VMware's mouse driver). Without one it follows only
    /// [`InputEvent::Motion`].
    AbsolutePointer(bool),
    /// The server now takes guest resolution requests ([`RfbClient::request_guest_size`]):
    /// VMware after its capability message, other servers once they send ExtendedDesktopSize.
    /// Whether the guest follows is up to it (VMware Tools, a resizable display). `false` once
    /// the server refuses one outright: this guest's size can't change.
    GuestResizable(bool),
    /// The guest's pointer shape changed. `None` while there is none to draw: the guest hides it
    /// (a text console sends one clear pixel), or the server hasn't sent one.
    Cursor(Option<Arc<CursorShape>>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Version,
    Security,
    VncChallenge,
    SecurityResult,
    ServerInit,
    Normal,
    Update { flags: u8, left: u16 },
}

/// How the server takes requests to change the guest's resolution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GuestResize {
    /// Not (yet): VMware before its capability message, other servers until ExtendedDesktopSize.
    No,
    /// The server refused a request as one it never takes; not asked again.
    Refused,
    /// VMware `7f 05`.
    Vmware,
    /// RFB SetDesktopSize for one screen, keeping the id and flags the server gave it.
    SetDesktopSize { id: u32, flags: u32 },
}

/// Our pixel format: 32 bpp, depth 24, little endian, true colour, R<<16 G<<8 B. The VMware
/// proxy already uses it, so the MKS dialect never needs SetPixelFormat.
const PIXEL_FORMAT: [u8; 16] = [32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0];

pub struct RfbClient {
    cfg: RfbConfig,
    phase: Phase,
    minor: u8,
    inbuf: Vec<u8>,
    out: VecDeque<Vec<u8>>,
    events: VecDeque<RfbEvent>,
    fb: Framebuffer,
    tight: Tight,
    cursor: Cursor,
    qemu_ext_key: bool,
    last_pointer: Option<(u16, u16, u8)>,
    /// VMware's guest takes no absolute positions: the pointer goes as relative motion, and
    /// the buttons held as it last went.
    relative: bool,
    relative_buttons: u8,
    /// Keys the guest holds down, oldest first, and a Windows key the user holds that the guest
    /// hasn't seen yet.
    held: Vec<KeyInput>,
    windows: Option<KeyInput>,
    guest_resize: GuestResize,
    /// A guest size asked for before the server allowed requests; it goes out when it does.
    pending_size: Option<(u16, u16)>,
    failed: Option<RfbError>,
}

impl RfbClient {
    pub fn new(cfg: RfbConfig) -> RfbClient {
        RfbClient {
            cfg,
            phase: Phase::Version,
            minor: 8,
            inbuf: Vec::new(),
            out: VecDeque::new(),
            events: VecDeque::new(),
            fb: Framebuffer::new(0, 0),
            tight: Tight::default(),
            cursor: Cursor::default(),
            qemu_ext_key: false,
            last_pointer: None,
            relative: false,
            relative_buttons: 0,
            held: Vec::new(),
            windows: None,
            guest_resize: GuestResize::No,
            pending_size: None,
            failed: None,
        }
    }

    /// Feeds bytes from the transport and decodes everything complete. Partial messages wait in
    /// a buffer for the next call. After an error, every later call returns it again.
    pub fn receive(&mut self, data: &[u8]) -> Result<(), RfbError> {
        if let Some(e) = &self.failed {
            return Err(e.clone());
        }
        let mut pending = std::mem::take(&mut self.inbuf);
        match self.receive_buffered(data, &mut pending) {
            Ok(()) => {
                self.inbuf = pending;
                Ok(())
            }
            Err(e) => {
                self.failed = Some(e.clone());
                Err(e)
            }
        }
    }

    fn receive_buffered(&mut self, mut data: &[u8], pending: &mut Vec<u8>) -> Result<(), RfbError> {
        while !data.is_empty() {
            if pending.is_empty() {
                // Parse complete messages directly from the caller's slice.
                let consumed = self.consume(data)?;
                let tail = &data[consumed..];
                check_limit("incomplete RFB bytes", tail.len(), PENDING_BYTES - 1)?;
                pending.extend_from_slice(tail);
                break;
            }

            // Feed a fragmented step incrementally so a large batch can still contain
            // arbitrarily many complete messages.
            let n = data.len().min(PENDING_BYTES - pending.len()).min(64 * 1024);
            let len = pending.len() + n;
            if len > pending.capacity() {
                let capacity = len
                    .max(pending.capacity().saturating_mul(2))
                    .min(PENDING_BYTES);
                pending.reserve_exact(capacity - pending.len());
            }
            pending.extend_from_slice(&data[..n]);
            data = &data[n..];
            let consumed = self.consume(pending)?;
            pending.drain(..consumed);
            check_limit("incomplete RFB bytes", pending.len(), PENDING_BYTES - 1)?;
        }
        Ok(())
    }

    fn consume(&mut self, buf: &[u8]) -> Result<usize, RfbError> {
        let mut at = 0;
        while at < buf.len() {
            match self.step(&buf[at..]) {
                Ok(n) => at += n,
                Err(Stop::More) => break,
                Err(Stop::Fail(e)) => return Err(e),
            }
        }
        Ok(at)
    }

    /// The next message to send, one per WebSocket frame.
    pub fn poll_transmit(&mut self) -> Option<Vec<u8>> {
        self.out.pop_front()
    }

    pub fn poll_event(&mut self) -> Option<RfbEvent> {
        self.events.pop_front()
    }

    pub fn framebuffer(&self) -> &Framebuffer {
        &self.fb
    }

    /// Where the screen changed since the last call (the whole screen after a resize), once it
    /// holds no half-applied update: one update may arrive over several WebSocket messages.
    pub fn take_frame(&mut self) -> Option<Vec<Rect>> {
        if matches!(self.phase, Phase::Update { .. }) {
            return None;
        }
        Some(self.fb.take_damage()).filter(|d| !d.is_empty())
    }

    /// Past ServerInit: the framebuffer is real and input can flow.
    pub fn is_ready(&self) -> bool {
        matches!(self.phase, Phase::Normal | Phase::Update { .. })
    }

    /// Queues input for the guest if the [`InputPolicy`] allows it. Returns whether anything
    /// was queued.
    pub fn input(&mut self, ev: InputEvent) -> bool {
        if !self.is_ready() {
            return false;
        }
        match (self.cfg.input, ev) {
            (InputPolicy::ViewOnly, _) => false,
            (InputPolicy::Full, InputEvent::Pointer { buttons, .. }) if self.relative => {
                let m = vmware::relative_buttons(&mut self.relative_buttons, buttons);
                m.map(|m| self.out.push_back(m)).is_some()
            }
            (InputPolicy::Full, InputEvent::Pointer { x, y, buttons }) => {
                self.pointer(x, y, buttons)
            }
            (InputPolicy::Full, InputEvent::Motion { dx, dy }) => {
                let m = vmware::relative_pointer(dx, dy, self.relative_buttons, 0, 0);
                let go = self.relative && (dx, dy) != (0, 0);
                go.then(|| self.out.push_back(m)).is_some()
            }
            (InputPolicy::Full, InputEvent::Key(k)) => self.held_key(k),
            (InputPolicy::Full, InputEvent::ReleaseKeys) => {
                self.windows = None;
                let held = std::mem::take(&mut self.held);
                for &k in held.iter().rev() {
                    self.key(KeyInput { down: false, ..k });
                }
                !held.is_empty()
            }
        }
    }

    /// Sends a key, keeping track of what the guest holds. Only held keys come up. The Windows
    /// key goes down only with the next key: ⌘Tab and ⌘Space switch apps on the Mac, and a lone
    /// Windows-key tap would open the guest's Start menu.
    fn held_key(&mut self, k: KeyInput) -> bool {
        let same = |h: &KeyInput| (h.scancode, h.keysym) == (k.scancode, k.keysym);
        let held = self.held.iter().position(same);
        match (k.down, held) {
            (false, None) => {
                self.windows.take_if(|w| same(w));
                return false;
            }
            (false, Some(i)) => {
                self.held.remove(i);
            }
            (true, None) if k.scancode.is_some_and(|sc| WINDOWS_KEYS.contains(&sc)) => {
                self.windows = Some(k);
                return false;
            }
            (true, None) => {
                if let Some(w) = self.windows.take()
                    && self.key(w)
                {
                    self.held.push(w);
                }
                self.held.push(k);
            }
            // The host repeating a held key.
            (true, Some(_)) => {}
        }
        self.key(k)
    }

    /// Whether the server takes guest resolution requests now (see [`RfbEvent::GuestResizable`]).
    #[cfg(test)]
    pub fn can_resize_guest(&self) -> bool {
        !matches!(self.guest_resize, GuestResize::No | GuestResize::Refused)
    }

    /// Asks the guest to change its resolution to `width` × `height`. Only with
    /// [`InputPolicy::Full`]: it changes the guest. Before the server allows requests the latest
    /// one waits and goes out when it does. A request for the current size isn't sent. The
    /// guest may ignore it (no VMware Tools, too little video memory); a change that happens
    /// arrives as [`RfbEvent::Resized`]. Returns whether anything was queued or held.
    pub fn request_guest_size(&mut self, width: u16, height: u16) -> bool {
        if self.cfg.input != InputPolicy::Full || desktop_size(width, height).is_err() {
            return false;
        }
        if !self.is_ready() || self.guest_resize == GuestResize::No {
            self.pending_size = Some((width, height));
            return true;
        }
        self.pending_size = None;
        if (width, height) == (self.fb.width(), self.fb.height()) {
            return false;
        }
        let msg = match self.guest_resize {
            GuestResize::No | GuestResize::Refused => return false,
            GuestResize::Vmware => vmware::resolution(width, height),
            GuestResize::SetDesktopSize { id, flags } => {
                let mut m = vec![251, 0];
                m.extend(width.to_be_bytes());
                m.extend(height.to_be_bytes());
                m.extend([1, 0]);
                m.extend(id.to_be_bytes());
                m.extend([0, 0, 0, 0]);
                m.extend(width.to_be_bytes());
                m.extend(height.to_be_bytes());
                m.extend(flags.to_be_bytes());
                m
            }
        };
        self.out.push_back(msg);
        true
    }

    /// The server allowed guest resolution requests: say so once, and send any that waited.
    fn allow_guest_resize(&mut self, how: GuestResize) {
        if self.guest_resize == GuestResize::Refused {
            return;
        }
        let first = self.guest_resize == GuestResize::No;
        self.guest_resize = how;
        if first {
            self.events.push_back(RfbEvent::GuestResizable(true));
            if let Some((w, h)) = self.pending_size.take() {
                self.request_guest_size(w, h);
            }
        }
    }

    fn pointer(&mut self, x: u16, y: u16, buttons: u8) -> bool {
        let x = x.min(self.fb.width().saturating_sub(1));
        let y = y.min(self.fb.height().saturating_sub(1));
        if self.last_pointer == Some((x, y, buttons)) {
            return false;
        }
        self.last_pointer = Some((x, y, buttons));
        let mut m = vec![5, buttons];
        m.extend(x.to_be_bytes());
        m.extend(y.to_be_bytes());
        self.out.push_back(m);
        true
    }

    fn key(&mut self, k: KeyInput) -> bool {
        let msg = match (self.cfg.dialect, k.scancode, k.keysym) {
            (Dialect::Vmware, Some(sc), _) => vmware::key(sc, k.down),
            (Dialect::Vmware, None, _) => return false,
            (Dialect::Qemu, Some(sc), ks) if self.qemu_ext_key => {
                // QEMU extended key event: E0 keys are sent as 0x80 | code.
                let xt = if sc & 0x100 != 0 {
                    (sc & 0x7f) | 0x80
                } else {
                    sc
                } as u32;
                let mut m = vec![255, 0];
                m.extend((k.down as u16).to_be_bytes());
                m.extend(ks.unwrap_or(0).to_be_bytes());
                m.extend(xt.to_be_bytes());
                m
            }
            (_, _, Some(ks)) => {
                let mut m = vec![4, k.down as u8, 0, 0];
                m.extend(ks.to_be_bytes());
                m
            }
            (_, _, None) => return false,
        };
        self.out.push_back(msg);
        true
    }

    fn step(&mut self, buf: &[u8]) -> Step<usize> {
        let mut r = Reader::new(buf);
        match self.phase {
            Phase::Version => self.version(&mut r)?,
            Phase::Security => self.security(&mut r)?,
            Phase::VncChallenge => {
                let c: [u8; 16] = r.take(16)?.try_into().expect("16 bytes");
                let pw = self
                    .cfg
                    .password
                    .as_ref()
                    .map(|p| p.expose_secret().as_bytes())
                    .unwrap_or(&[]);
                self.out
                    .push_back(crate::vncauth::response(pw, &c).to_vec());
                self.phase = Phase::SecurityResult;
            }
            Phase::SecurityResult => {
                if r.u32()? != 0 {
                    let why = if self.minor >= 8 {
                        reason(&mut r)?
                    } else {
                        String::new()
                    };
                    return Err(RfbError::Auth(if why.is_empty() {
                        "server refused the credentials".into()
                    } else {
                        why
                    })
                    .into());
                }
                self.client_init();
            }
            Phase::ServerInit => self.server_init(&mut r)?,
            Phase::Normal => self.message(&mut r)?,
            Phase::Update { flags, left } => self.rect(&mut r, flags, left)?,
        }
        Ok(r.pos())
    }

    fn version(&mut self, r: &mut Reader<'_>) -> Step<()> {
        let v = r.take(12)?;
        let bad = || RfbError::Protocol("server greeting is not RFB".into());
        if &v[..4] != b"RFB " || v[7] != b'.' || v[11] != b'\n' {
            return Err(bad().into());
        }
        let num = |s: &[u8]| {
            std::str::from_utf8(s)
                .ok()
                .and_then(|s| s.parse::<u32>().ok())
        };
        let (major, minor) = (
            num(&v[4..7]).ok_or_else(bad)?,
            num(&v[8..11]).ok_or_else(bad)?,
        );
        self.minor = match (major, minor) {
            (3, m) if m >= 8 => 8,
            (3, 7) => 7,
            (3, _) => 3,
            _ => 8,
        };
        self.out
            .push_back(format!("RFB 003.00{}\n", self.minor).into_bytes());
        self.phase = Phase::Security;
        Ok(())
    }

    fn security(&mut self, r: &mut Reader<'_>) -> Step<()> {
        let have_pw = self.cfg.password.is_some();
        let chosen = if self.minor >= 7 {
            let n = r.u8()?;
            if n == 0 {
                return Err(RfbError::Auth(reason(r)?).into());
            }
            let types = r.take(n as usize)?;
            let pick = if have_pw && types.contains(&2) {
                2
            } else if types.contains(&1) {
                1
            } else if types.contains(&2) {
                return Err(RfbError::Auth(
                    "server wants a VNC password and none was given".into(),
                )
                .into());
            } else {
                return Err(RfbError::Unsupported(format!("security types {types:?}")).into());
            };
            self.out.push_back(vec![pick]);
            pick
        } else {
            match r.u32()? {
                0 => return Err(RfbError::Auth(reason(r)?).into()),
                t @ (1 | 2) => t as u8,
                t => return Err(RfbError::Unsupported(format!("security type {t}")).into()),
            }
        };
        match chosen {
            2 => self.phase = Phase::VncChallenge,
            _ if self.minor >= 8 => self.phase = Phase::SecurityResult,
            _ => self.client_init(),
        }
        Ok(())
    }

    fn client_init(&mut self) {
        // Shared: other viewers stay connected.
        self.out.push_back(vec![1]);
        self.phase = Phase::ServerInit;
    }

    fn server_init(&mut self, r: &mut Reader<'_>) -> Step<()> {
        let (w, h) = (r.u16()?, r.u16()?);
        desktop_size(w, h)?;
        let pf = r.take(16)?;
        let len = r.u32()? as usize;
        check_limit("desktop name bytes", len, TEXT_BYTES)?;
        let name = String::from_utf8_lossy(r.take(len)?).into_owned();
        self.fb = Framebuffer::new(w, h);
        self.events.push_back(RfbEvent::Connected {
            width: w,
            height: h,
            name,
        });
        if self.cfg.dialect != Dialect::Vmware || pf[..13] != PIXEL_FORMAT[..13] {
            let mut m = vec![0, 0, 0, 0];
            m.extend(PIXEL_FORMAT);
            self.out.push_back(m);
        }
        let encs = match self.cfg.dialect {
            Dialect::Qemu => QEMU_ENCODINGS,
            Dialect::Vmware => {
                // Once with WMVz, which unlocks resolution requests, then without it right away.
                self.out.push_back(set_encodings(
                    &[&[vmware::WMV_CAPS], vmware::ENCODINGS].concat(),
                ));
                vmware::ENCODINGS
            }
        };
        self.out.push_back(set_encodings(encs));
        self.request(false);
        self.phase = Phase::Normal;
        Ok(())
    }

    /// A keepalive for a server that must not get a WebSocket Ping: VMware's MKS closes the
    /// connection on one (code 1000, no reason). Asks for one pixel instead (a non-incremental
    /// 1x1 request at 0,0), which ESXi and Cloud Director answer with a small update (the 16x16 tile
    /// at 0,0, or just the capability flags). `false` for the other dialects, which answer a Ping,
    /// so the caller sends that.
    pub fn keepalive(&mut self) -> bool {
        let vmware = self.cfg.dialect == Dialect::Vmware;
        if vmware && self.is_ready() {
            self.out.push_back(vec![3, 0, 0, 0, 0, 0, 0, 1, 0, 1]);
        }
        vmware
    }

    fn request(&mut self, incremental: bool) {
        let mut m = vec![3, incremental as u8, 0, 0, 0, 0];
        m.extend(self.fb.width().to_be_bytes());
        m.extend(self.fb.height().to_be_bytes());
        self.out.push_back(m);
    }

    fn message(&mut self, r: &mut Reader<'_>) -> Step<()> {
        match r.u8()? {
            0 => {
                let flags = r.u8()?;
                let n = r.u16()?;
                self.phase = Phase::Update { flags, left: n };
                if n == 0 {
                    self.finish_update(flags);
                }
            }
            1 => {
                r.take(1)?;
                let _first = r.u16()?;
                let n = r.u16()? as usize;
                r.take(n * 6)?;
            }
            // Bell.
            2 => {}
            // The guest's clipboard, skipped. A negative length is the extended format.
            3 => {
                r.take(3)?;
                let len = r.i32()?;
                let size = check_limit("clipboard bytes", len.unsigned_abs() as usize, TEXT_BYTES)?;
                r.take(size)?;
            }
            vmware::MSG if self.cfg.dialect == Dialect::Vmware => {
                let sub = r.u8()?;
                let len = r.u16()? as usize;
                r.take(len.saturating_sub(4))?;
                if sub == vmware::SERVER_CAPS {
                    self.allow_guest_resize(GuestResize::Vmware);
                }
            }
            t => {
                return Err(
                    RfbError::Protocol(format!("unknown server message type 0x{t:02x}")).into(),
                );
            }
        }
        Ok(())
    }

    fn finish_update(&mut self, flags: u8) {
        self.phase = Phase::Normal;
        if self.cfg.dialect == Dialect::Vmware {
            self.out.push_back(vmware::ack(flags));
        } else {
            self.request(true);
        }
    }

    fn resize(&mut self, w: u16, h: u16) -> Step<()> {
        desktop_size(w, h)?;
        // Same size (ExtendedDesktopSize announcing the layout, or a refused request): nothing
        // changed, and no full update has to follow, so the pixels stay.
        if (w, h) == (self.fb.width(), self.fb.height()) {
            return Ok(());
        }
        self.fb = Framebuffer::new(w, h);
        self.fb.touch(Rect::new(0, 0, w, h));
        self.last_pointer = None;
        self.events.push_back(RfbEvent::Resized {
            width: w,
            height: h,
        });
        Ok(())
    }

    // Containment also bounds Raw and Tight pixel counts by the validated desktop.
    fn check_rect(&self, rect: Rect) -> Step<()> {
        if rect != rect.clip(self.fb.width(), self.fb.height()) {
            return Err(RfbError::Protocol(format!(
                "rectangle {rect:?} is outside the framebuffer"
            ))
            .into());
        }
        Ok(())
    }

    fn rect(&mut self, r: &mut Reader<'_>, flags: u8, left: u16) -> Step<()> {
        let rect = Rect::new(r.u16()?, r.u16()?, r.u16()?, r.u16()?);
        let e = r.i32()?;
        let (w, h) = (rect.w as usize, rect.h as usize);
        let mut last = false;
        match e {
            enc::RAW => {
                self.check_rect(rect)?;
                let px = r.take(w * h * 4)?;
                self.fb.blit_bgrx(rect, px);
            }
            enc::COPY_RECT => {
                self.check_rect(rect)?;
                let (sx, sy) = (r.u16()?, r.u16()?);
                self.check_rect(Rect::new(sx, sy, rect.w, rect.h))?;
                self.fb.copy(rect, sx, sy);
            }
            enc::TIGHT | enc::TIGHT_PNG => {
                self.check_rect(rect)?;
                if let Drawn::Skipped(why) = self.tight.rect(r, rect, &mut self.fb)? {
                    tracing::debug!(why, "skipped an undecodable rectangle");
                }
            }
            enc::DESKTOP_SIZE => self.resize(rect.w, rect.h)?,
            enc::EXT_DESKTOP_SIZE => {
                let n = r.u8()? as usize;
                r.take(3)?;
                let screens = r.take(n * 16)?;
                // x is why it came (1: our request), y the request's status; 0 is a change or success.
                // Status 1 is prohibited and 3 a layout the display can't take (QEMU's std VGA,
                // Proxmox's default): it never will, so stop asking. Others leave it to the guest
                // (4: passed on to it).
                match (rect.x, rect.y) {
                    (_, 0) => self.resize(rect.w, rect.h)?,
                    (1, 1 | 3) => {
                        self.guest_resize = GuestResize::Refused;
                        self.events.push_back(RfbEvent::GuestResizable(false));
                    }
                    _ => {}
                }
                if let Some(s) = screens.get(..16) {
                    let id = u32::from_be_bytes(s[0..4].try_into().expect("4 bytes"));
                    let flags = u32::from_be_bytes(s[12..16].try_into().expect("4 bytes"));
                    self.allow_guest_resize(GuestResize::SetDesktopSize { id, flags });
                }
            }
            enc::LAST_RECT => last = true,
            enc::CURSOR => self.events.extend(self.cursor.rfb(r, rect)?),
            enc::QEMU_EXT_KEY => self.qemu_ext_key = true,
            enc::QEMU_LED_STATE => {
                let leds = r.u8()?;
                self.events.push_back(RfbEvent::Leds(leds as u32));
            }
            e if self.cfg.dialect == Dialect::Vmware => self.vmware_rect(r, e, rect)?,
            e => {
                return Err(
                    RfbError::Unsupported(format!("rectangle encoding {e}{}", fourcc(e))).into(),
                );
            }
        }
        let left = left.saturating_sub(1);
        if left == 0 || last {
            self.finish_update(flags);
        } else {
            self.phase = Phase::Update { flags, left };
        }
        Ok(())
    }

    fn vmware_rect(&mut self, r: &mut Reader<'_>, e: i32, rect: Rect) -> Step<()> {
        match e {
            vmware::WMV_CURSOR => self.events.extend(self.cursor.vmware(r, rect)?),
            vmware::WMV_CURSOR_STATE => {
                let flags = r.u16()?;
                let absolute = flags & vmware::CURSOR_ABSOLUTE != 0;
                self.relative = !absolute;
                self.events.push_back(RfbEvent::AbsolutePointer(absolute));
                let visible = flags & vmware::CURSOR_VISIBLE != 0;
                self.events.extend(self.cursor.set_visible(visible));
            }
            // The server moved the pointer; no payload.
            vmware::WMV_CURSOR_POS => {}
            vmware::WMV_KEY_REPEAT => {
                r.take(10)?;
            }
            vmware::WMV_LEDS => {
                let leds = r.u32()?;
                self.events.push_back(RfbEvent::Leds(leds));
            }
            vmware::WMV_CAPS64 => {
                r.take(8)?;
            }
            e => {
                return Err(RfbError::Unsupported(format!(
                    "VMware rectangle encoding 0x{e:08x}{}",
                    fourcc(e)
                ))
                .into());
            }
        }
        Ok(())
    }
}

fn set_encodings(encs: &[i32]) -> Vec<u8> {
    let mut m = vec![2, 0];
    m.extend((encs.len() as u16).to_be_bytes());
    encs.iter().for_each(|e| m.extend(e.to_be_bytes()));
    m
}

fn reason(r: &mut Reader<'_>) -> Step<String> {
    let len = r.u32()? as usize;
    check_limit("authentication reason bytes", len, TEXT_BYTES)?;
    // QEMU ends it with a NUL.
    let why = String::from_utf8_lossy(r.take(len)?);
    Ok(why.trim_end_matches(char::is_control).to_owned())
}

fn fourcc(e: i32) -> String {
    let b = e.to_be_bytes();
    if b[..3] == *b"WMV" {
        format!(" ('WMV\\x{:02x}')", b[3])
    } else {
        String::new()
    }
}

#[cfg(test)]
#[path = "client_tests.rs"]
pub(crate) mod tests;
