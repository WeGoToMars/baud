//! A console connection owned by the app: protocol on tokio, pixels into a Rune [`Pixels`].

mod typing;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use baud_core::ConsoleEndpoint;
use baud_core::tuning::{FIT_CHECK, FIT_MIN, FIT_POLL, FIT_SETTLE};
use baud_rfb::{
    Connection, CursorShape, DisconnectReason, FrameSink, Framebuffer, InputEvent, InputPolicy,
    KeyCode, Rect, RfbEvent,
};
use rune::{ClipboardContent, Cursor, CursorImage, Pixels};
use tokio::sync::watch;

use crate::stats::{ConsoleStats, Meter, Protocol};
use typing::Job;
pub use typing::{TypeTextError, Typing, TypingProgress};

/// Where a session is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConsoleStatus {
    Connecting,
    Connected {
        width: u16,
        height: u16,
        name: String,
    },
    Disconnected(DisconnectReason),
}

type Notify = Arc<dyn Fn() + Send + Sync>;

/// Clipboard activity for this connection.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct ClipboardActivity {
    /// When baud last wrote text to the connection. The guest doesn't confirm delivery.
    pub sent: Option<Instant>,
    /// When plain text last arrived, even if the guest has since cleared it.
    pub received: Option<Instant>,
    /// Whether there is still text to copy.
    pub available: bool,
}

struct State {
    status: ConsoleStatus,
    size: Option<(u16, u16)>,
    /// Keyboard LED bits: Scroll 1, Num 2, Caps 4.
    leds: u32,
    /// Whether the guest takes absolute pointer positions; `None` until the server says.
    absolute_pointer: Option<bool>,
    /// Whether the server takes guest resolution requests, as it last said.
    guest_resizable: bool,
    /// The last fit the guest didn't grow to.
    fit_shortfall: Option<FitShortfall>,
    /// The guest pointer as we last sent it, and the buttons held.
    pointer: Option<(u16, u16)>,
    buttons: u8,
    /// The guest's pointer shape; `None` while hidden or not sent yet.
    cursor: Option<Arc<CursorShape>>,
    /// `cursor` as the host's pointer draws it.
    host_cursor: Option<CursorImage>,
    clipboard: ClipboardActivity,
    // Keep only the latest text. Rune wipes its buffer when replaced or disconnected.
    guest_text: Option<ClipboardContent>,
}

impl State {
    /// The pointer a capture draws, and where its hotspot goes.
    fn drawn_pointer(&self) -> Option<(Arc<CursorShape>, (u16, u16))> {
        if self.absolute_pointer == Some(false) {
            return None;
        }
        Some((self.cursor.clone()?, self.pointer?))
    }
}

/// What [`ConsoleMonitor::changes`] reports. Each count only grows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Changes {
    /// Frames published so far.
    pub frames: u64,
    /// Changes to the pointer a capture draws: its shape, position, or whether it's drawn.
    pub pointer: u64,
    /// The connection is over.
    pub done: bool,
}

/// A copy of the guest's screen at its own resolution: see [`ConsoleMonitor::capture`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Capture {
    pub width: u32,
    pub height: u32,
    /// `width * height * 4` bytes of opaque RGBA, rows top first.
    pub rgba: Vec<u8>,
}

struct Shared {
    pixels: Pixels,
    state: Mutex<State>,
    notify: Mutex<Option<Notify>>,
    progress: watch::Sender<Changes>,
    conn: Mutex<Option<Connection>>,
    policy: InputPolicy,
    meter: Mutex<Meter>,
    protocol: Protocol,
    /// Where typing jobs run.
    rt: tokio::runtime::Handle,
    /// The text being typed, if any.
    typing: Mutex<Option<Arc<Job>>>,
    /// Input from the person at the app: see [`ConsoleSession::owner_input`].
    owner_input: AtomicU64,
    /// Whether to fit the guest's resolution to the view, and the view's size.
    fit: watch::Sender<Fit>,
    /// The view's relative motion not sent yet: less than a guest pixel. Here, as views are
    /// rebuilt all the time.
    motion_rest: Mutex<[f32; 2]>,
}

/// What [`ConsoleSession::fit_guest`] and [`ConsoleSession::set_view_size`] asked for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Fit {
    on: bool,
    view: Option<(u16, u16)>,
}

/// A resolution the guest was asked for and didn't grow to: see [`ConsoleSession::fit_shortfall`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FitShortfall {
    pub asked: (u16, u16),
    pub got: (u16, u16),
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn meter(&self) -> MutexGuard<'_, Meter> {
        self.meter.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn new(policy: InputPolicy, protocol: Protocol, rt: tokio::runtime::Handle) -> Shared {
        let (progress, _) = watch::channel(Changes::default());
        Shared {
            pixels: Pixels::new(),
            state: Mutex::new(State {
                status: ConsoleStatus::Connecting,
                size: None,
                leds: 0,
                absolute_pointer: None,
                guest_resizable: false,
                fit_shortfall: None,
                pointer: None,
                buttons: 0,
                cursor: None,
                host_cursor: None,
                clipboard: ClipboardActivity::default(),
                guest_text: None,
            }),
            notify: Mutex::new(None),
            progress,
            conn: Mutex::new(None),
            policy,
            meter: Mutex::default(),
            protocol,
            rt,
            typing: Mutex::new(None),
            owner_input: AtomicU64::new(0),
            fit: watch::channel(Fit::default()).0,
            motion_rest: Mutex::default(),
        }
    }

    fn changed(&self) {
        let f = self
            .notify
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(f) = f {
            f();
        }
    }

    /// Unlocks `st`, then wakes captures if the pointer they draw differs from `drawn`. The
    /// watch is sent outside the state lock: a capture may hold the watch while it locks.
    fn pointer_changed(
        &self,
        st: MutexGuard<'_, State>,
        drawn: Option<(Arc<CursorShape>, (u16, u16))>,
    ) {
        let changed = st.drawn_pointer() != drawn;
        drop(st);
        if changed {
            self.progress.send_modify(|p| p.pointer += 1);
        }
    }

    fn send(&self, ev: InputEvent) {
        if self.policy == InputPolicy::ViewOnly {
            return;
        }
        if let InputEvent::Pointer { x, y, buttons } = ev {
            let mut st = self.state();
            let drawn = st.drawn_pointer();
            st.pointer = Some((x, y));
            st.buttons = buttons;
            self.pointer_changed(st, drawn);
        }
        if let Some(c) = self.conn.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            c.input(ev);
        }
    }
}

/// The guest resolution for a view `w` × `h` points wide: one guest pixel per point, so text in
/// the guest is the size of the app's own (a HiDPI display scales it up, as VMware's own clients
/// do by default). Never below [`FIT_MIN`].
fn fit_size(w: f32, h: f32) -> (u16, u16) {
    let px = |v: f32, min: u16| (v.floor().clamp(0.0, u16::MAX as f32) as u16).max(min);
    (px(w, FIT_MIN.0), px(h, FIT_MIN.1))
}

/// Asks the guest to match the view once its size settles, until the connection ends.
async fn run_fit(shared: Arc<Shared>) {
    let mut fit = shared.fit.subscribe();
    // The view may have asked already.
    fit.mark_changed();
    let mut progress = shared.progress.subscribe();
    loop {
        tokio::select! {
            changed = fit.changed() => if changed.is_err() { return },
            _ = progress.wait_for(|p| p.done) => return,
        }
        // Wait out a drag: each change restarts the clock.
        loop {
            tokio::select! {
                changed = fit.changed() => if changed.is_err() { return },
                _ = tokio::time::sleep(FIT_SETTLE) => break,
            }
        }
        let want = *fit.borrow_and_update();
        let (true, Some(asked)) = (want.on, want.view) else {
            continue;
        };
        // Before the server allows requests, the protocol client holds this one; there is
        // nothing to time yet.
        let timed = shared.state().guest_resizable;
        let sent = shared
            .conn
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|c| c.request_guest_size(asked.0, asked.1));
        if sent.is_some()
            && timed
            && let Some(got) = guest_answer(&shared, &mut fit, asked).await
        {
            note_shortfall(
                &shared,
                (got.0 < asked.0 || got.1 < asked.1).then_some(FitShortfall { asked, got }),
            );
        }
    }
}

/// The guest's size once it reaches `asked` or [`FIT_CHECK`] passes; `None` when a newer
/// request, a refusal or the end of the connection makes the answer moot.
async fn guest_answer(
    shared: &Shared,
    fit: &mut watch::Receiver<Fit>,
    asked: (u16, u16),
) -> Option<(u16, u16)> {
    let deadline = tokio::time::Instant::now() + FIT_CHECK;
    loop {
        let (gone, size) = {
            let st = shared.state();
            let gone = matches!(st.status, ConsoleStatus::Disconnected(_));
            (gone || !st.guest_resizable, st.size)
        };
        if gone {
            return None;
        }
        if size == Some(asked) || tokio::time::Instant::now() >= deadline {
            return size;
        }
        if fit.has_changed().unwrap_or(true) {
            return None;
        }
        tokio::time::sleep(FIT_POLL).await;
    }
}

fn note_shortfall(shared: &Shared, short: Option<FitShortfall>) {
    let old = std::mem::replace(&mut shared.state().fit_shortfall, short);
    if old != short {
        shared.changed();
    }
}

/// One live console. Cheap to clone; the connection closes when [`ConsoleSession::close`] is
/// called or the last clone drops.
#[derive(Clone)]
pub struct ConsoleSession {
    shared: Arc<Shared>,
    _closer: Arc<Closer>,
}

struct Closer(Arc<Shared>);

impl Drop for Closer {
    fn drop(&mut self) {
        if let Some(c) = self.0.conn.lock().unwrap_or_else(|e| e.into_inner()).take() {
            c.close();
        }
    }
}

impl ConsoleSession {
    /// Connects on `rt`. Returns immediately; watch [`ConsoleSession::status`].
    pub fn connect_on(
        rt: &tokio::runtime::Handle,
        endpoint: ConsoleEndpoint,
        input: InputPolicy,
    ) -> ConsoleSession {
        let shared = Arc::new(Shared::new(input, Protocol::of(&endpoint), rt.clone()));
        let sink = Sink {
            shared: shared.clone(),
        };
        let conn = Connection::spawn(rt, endpoint, input, sink);
        *shared.conn.lock().unwrap_or_else(|e| e.into_inner()) = Some(conn);
        if shared.policy == InputPolicy::Full {
            rt.spawn(run_fit(shared.clone()));
        }
        ConsoleSession {
            _closer: Arc::new(Closer(shared.clone())),
            shared,
        }
    }

    /// The screen, for `El::pixels_fit`. Updated from the connection's thread; Rune wakes only
    /// the windows that show it.
    pub fn pixels(&self) -> &Pixels {
        &self.shared.pixels
    }

    pub fn status(&self) -> ConsoleStatus {
        self.shared.state().status.clone()
    }

    /// Framebuffer size once connected.
    pub fn size(&self) -> Option<(u16, u16)> {
        self.shared.state().size
    }

    /// Frames published to [`ConsoleSession::pixels`] so far.
    pub fn frames(&self) -> u64 {
        self.shared.progress.borrow().frames
    }

    /// Whether the guest takes absolute pointer positions: `Some(false)` means it ignores the
    /// mouse (VMware without a VMMouse driver, e.g. Windows before VMware Tools). `None` when
    /// the server hasn't said, which plain VNC and QEMU never do.
    pub fn absolute_pointer(&self) -> Option<bool> {
        self.shared.state().absolute_pointer
    }

    pub fn input_policy(&self) -> InputPolicy {
        self.shared.policy
    }

    /// Whether the server takes guest resolution requests, so [`ConsoleSession::fit_guest`] can
    /// work (the guest also needs VMware Tools or a resizable display). False on view-only
    /// sessions, which never change the guest, and for good once the server refuses one.
    pub fn can_fit_guest(&self) -> bool {
        self.shared.policy == InputPolicy::Full && self.shared.state().guest_resizable
    }

    /// Keeps the guest's resolution matched to the view (see [`ConsoleSession::set_view_size`]):
    /// when turned on, and whenever the view's size settles for [`FIT_SETTLE`]. Turning it off
    /// leaves the guest as it is. Only [`InputPolicy::Full`] sessions send anything. Requests
    /// made before the server allows them go out when it does.
    pub fn fit_guest(&self, on: bool) {
        self.shared
            .fit
            .send_if_modified(|f| std::mem::replace(&mut f.on, on) != on);
        if !on {
            note_shortfall(&self.shared, None);
        }
    }

    /// The last fit the guest didn't grow to within [`FIT_CHECK`], until a later one works or
    /// fitting is turned off. On VMware the usual cause is the guest's video memory (4 MB holds
    /// 1280 × 800), else VMware Tools not running.
    pub fn fit_shortfall(&self) -> Option<FitShortfall> {
        self.shared.state().fit_shortfall
    }

    /// The size, in points, the view has for the guest's screen. [`ConsoleView`](crate::ConsoleView)
    /// reports it as it lays out.
    pub fn set_view_size(&self, width: f32, height: f32) {
        let size = fit_size(width, height);
        self.shared
            .fit
            .send_if_modified(|f| f.view.replace(size) != Some(size));
    }

    /// Totals as of now. Nothing calls back when these change: a status bar asks again on its
    /// own clock (about once a second), and works out rates from that.
    pub fn stats(&self) -> ConsoleStats {
        self.shared.meter().stats(Instant::now())
    }

    /// The console protocol.
    pub fn protocol(&self) -> Protocol {
        self.shared.protocol
    }

    /// Calls `f` when status, size, LEDs, the guest's pointer shape, typing progress or clipboard
    /// activity change.
    /// Use `move || handle.update(|_, _| {})` to rebuild the view.
    pub fn on_change(&self, f: impl Fn() + Send + Sync + 'static) {
        *self.shared.notify.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(f));
    }

    /// Sends input; the session's [`InputPolicy`] decides what reaches the guest. It doesn't
    /// count as the owner's ([`ConsoleSession::owner_input`]).
    pub fn input(&self, ev: InputEvent) {
        self.shared.send(ev);
    }

    /// How many keys, pointer buttons and wheel notches the person at the app has pressed in
    /// this console: in a [`ConsoleView`](crate::ConsoleView) (moving the pointer doesn't count),
    /// or through the app's own controls, which count with
    /// [`ConsoleSession::note_owner_input`]. Input sent with [`ConsoleSession::input`],
    /// [`ConsoleSession::send_keys`] or [`ConsoleSession::type_text`] doesn't count, so a
    /// program driving the console reads this before and after its own input to see whether
    /// the owner took over. It only grows, and goes up before the input it counts is sent.
    pub fn owner_input(&self) -> u64 {
        self.shared.owner_input.load(Ordering::SeqCst)
    }

    /// Counts one action by the person at the app on this console's input outside the view,
    /// such as a toolbar's Ctrl+Alt+Del or its Stop typing: see [`ConsoleSession::owner_input`].
    /// Call it before the action, so a program watching never sees the effect without the count.
    pub fn note_owner_input(&self) {
        self.shared.owner_input.fetch_add(1, Ordering::SeqCst);
    }

    /// Presses `keys` in order and releases them in reverse, as a person holding a chord does:
    /// `[Ctrl, Alt, Delete]` sends Ctrl↓ Alt↓ Delete↓ Delete↑ Alt↑ Ctrl↑. Each key carries its
    /// scancode and keysym, so every dialect sends the form it understands. Subject to the
    /// session's [`InputPolicy`] like any other input.
    pub fn send_keys(&self, keys: &[KeyCode]) {
        for k in keys {
            self.input(InputEvent::Key(k.input(true)));
        }
        for k in keys.iter().rev() {
            self.input(InputEvent::Key(k.input(false)));
        }
    }

    /// Whether both handles share the same console connection.
    pub fn same_connection(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.shared, &other.shared)
    }

    pub fn clipboard_activity(&self) -> ClipboardActivity {
        self.shared.state().clipboard
    }

    /// The most recent plain text and its arrival time, for an explicit copy.
    pub fn guest_clipboard(&self) -> Option<(Instant, ClipboardContent)> {
        let st = self.shared.state();
        Some((st.clipboard.received?, st.guest_text.clone()?))
    }

    /// Returns `true` if the session queued the text. [`ClipboardActivity::sent`]
    /// updates once the connection finishes writing it.
    pub fn send_clipboard(&self, text: &str) -> bool {
        if self.input_policy() != InputPolicy::Full
            || !matches!(self.status(), ConsoleStatus::Connected { .. })
            || text.contains('\0')
        {
            return false;
        }
        let conn = self.shared.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.as_ref().is_some_and(|c| c.set_clipboard(text))
    }

    /// The view's relative motion not sent yet ([`Shared::motion_rest`]).
    pub(crate) fn motion_rest(&self) -> MutexGuard<'_, [f32; 2]> {
        self.shared
            .motion_rest
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// The guest's pointer shape as a host pointer, one guest pixel per point, while the guest
    /// follows absolute positions. `None` until the guest sends one, or while it hides it.
    pub fn cursor(&self) -> Option<Cursor> {
        let st = self.shared.state();
        let followed = st.absolute_pointer != Some(false);
        st.host_cursor.filter(|_| followed).map(Cursor::Image)
    }

    /// A read-only handle on this session's screen and status, for views that must never send
    /// input (a picture-in-picture monitor), screenshots and recordings. It has no way to send,
    /// and doesn't keep the connection open.
    pub fn monitor(&self) -> ConsoleMonitor {
        ConsoleMonitor {
            shared: self.shared.clone(),
        }
    }

    /// The guest pointer as last sent, in framebuffer pixels (`None` before the first move),
    /// and the buttons held, as [`baud_rfb::buttons`] bits.
    pub fn pointer(&self) -> (Option<(u16, u16)>, u8) {
        let st = self.shared.state();
        (st.pointer, st.buttons)
    }

    pub fn close(&self) {
        if let Some(c) = self
            .shared
            .conn
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            c.close();
        }
    }
}

/// What a view-only console may see of a session: its screen and status, and nothing that
/// sends. See [`ConsoleSession::monitor`].
#[derive(Clone)]
pub struct ConsoleMonitor {
    shared: Arc<Shared>,
}

impl ConsoleMonitor {
    pub fn pixels(&self) -> &Pixels {
        &self.shared.pixels
    }

    pub fn status(&self) -> ConsoleStatus {
        self.shared.state().status.clone()
    }

    pub fn size(&self) -> Option<(u16, u16)> {
        self.shared.state().size
    }

    pub fn frames(&self) -> u64 {
        self.shared.progress.borrow().frames
    }

    /// A copy of the current frame, `None` before the first. With `include_pointer`, the guest's
    /// pointer is drawn in at the last position sent to the guest, unless the guest takes no
    /// absolute positions or hides it. The live view shows it as the host's pointer instead
    /// ([`ConsoleSession::cursor`]). One copy of the frame per call; the connection doesn't
    /// wait for it.
    pub fn capture(&self, include_pointer: bool) -> Option<Capture> {
        let pointer = include_pointer.then(|| self.shared.state().drawn_pointer());
        let (width, height, mut rgba) = self.shared.pixels.to_rgba()?;
        if let Some((shape, at)) = pointer.flatten() {
            shape.draw(&mut rgba, width, height, at);
        }
        Some(Capture {
            width,
            height,
            rgba,
        })
    }

    /// Changes as they happen: a new frame, a change to the pointer a capture draws, and the end
    /// of the connection. Copy the value out (`*rx.borrow_and_update()`) instead of holding the
    /// borrow: the connection can't publish a frame while one is held.
    pub fn changes(&self) -> watch::Receiver<Changes> {
        self.shared.progress.subscribe()
    }
}

/// Receives decoded output on the tokio task: copy pixels, hand them to Rune, done.
pub(crate) struct Sink {
    shared: Arc<Shared>,
}

impl FrameSink for Sink {
    fn frame(&mut self, fb: &Framebuffer, damage: &[Rect]) {
        // Only the changed rectangles are copied and uploaded: a blinking cursor costs about a
        // kilobyte, not the whole screen (4 MB at 1280 × 800). Rune copies the whole frame when
        // it has none yet or the size changed.
        let rects: Vec<[u32; 4]> = damage
            .iter()
            .map(|r| [r.x, r.y, r.w, r.h].map(u32::from))
            .collect();
        let (w, h) = (fb.width().into(), fb.height().into());
        self.shared.pixels.update_rects(w, h, fb.rgba(), &rects);
        let frames = {
            let mut m = self.shared.meter();
            m.totals.frames += 1;
            m.totals.frames
        };
        self.shared.progress.send_modify(|p| p.frames = frames);
        // The view shows "Connecting…" until the first frame; later frames reach the screen
        // through `Pixels` without a rebuild.
        if frames == 1 {
            self.shared.changed();
        }
    }

    fn event(&mut self, event: RfbEvent) {
        let mut st = self.shared.state();
        let drawn = st.drawn_pointer();
        let changed = match event {
            RfbEvent::Connected {
                width,
                height,
                name,
            } => {
                self.shared
                    .meter()
                    .connected_at
                    .get_or_insert(Instant::now());
                st.size = Some((width, height));
                st.status = ConsoleStatus::Connected {
                    width,
                    height,
                    name,
                };
                true
            }
            RfbEvent::Resized { width, height } => {
                st.size = Some((width, height));
                if let ConsoleStatus::Connected {
                    width: w,
                    height: h,
                    ..
                } = &mut st.status
                {
                    (*w, *h) = (width, height);
                }
                true
            }
            RfbEvent::Leds(l) => std::mem::replace(&mut st.leds, l) != l,
            RfbEvent::AbsolutePointer(a) => st.absolute_pointer.replace(a) != Some(a),
            RfbEvent::GuestResizable(b) => std::mem::replace(&mut st.guest_resizable, b) != b,
            // Captures draw it, and the view shows it as the host's pointer.
            RfbEvent::Cursor(c) => {
                st.host_cursor = c.as_deref().and_then(host_cursor);
                st.cursor = c;
                true
            }
            RfbEvent::Clipboard(cut) => {
                if self.shared.policy != InputPolicy::Full {
                    return;
                }
                // Clear stale text on empty messages, extended messages or data with NUL bytes.
                let available = cut.length > 0 && !cut.bytes.contains(&0);
                st.guest_text = available.then(|| {
                    // Some RFB servers still send Latin-1.
                    let text = match std::str::from_utf8(&cut.bytes) {
                        Ok(text) => text.to_owned(),
                        Err(_) => cut.bytes.iter().copied().map(char::from).collect(),
                    };
                    ClipboardContent::new(text)
                });
                if available {
                    st.clipboard.received = Some(Instant::now());
                }
                st.clipboard.available = available;
                true
            }
        };
        self.shared.pointer_changed(st, drawn);
        if changed {
            self.shared.changed();
        }
    }

    fn clipboard_sent(&mut self) {
        self.shared.state().clipboard.sent = Some(Instant::now());
        self.shared.changed();
    }

    fn traffic(&mut self, received: usize, sent: usize) {
        let mut m = self.shared.meter();
        m.totals.received += received as u64;
        m.totals.sent += sent as u64;
    }

    fn disconnected(&mut self, reason: &DisconnectReason) {
        {
            let mut st = self.shared.state();
            st.status = ConsoleStatus::Disconnected(reason.clone());
            st.guest_text = None;
            st.clipboard = ClipboardActivity::default();
        }
        self.shared.progress.send_modify(|p| p.done = true);
        self.shared.changed();
    }
}

/// `shape` as Rune draws a pointer: straight alpha, one pixel per point.
fn host_cursor(shape: &CursorShape) -> Option<CursorImage> {
    let mut rgba = shape.rgba.clone();
    for p in rgba.as_chunks_mut::<4>().0 {
        let a = u16::from(p[3]);
        // A color above its alpha isn't premultiplied: clamp it, as `CursorShape::draw` does.
        for c in &mut p[..3] {
            *c = (u16::from(*c).min(a) * 255 + a / 2)
                .checked_div(a)
                .unwrap_or(0) as u8;
        }
    }
    let hot = [shape.hotspot.0.into(), shape.hotspot.1.into()];
    CursorImage::rgba(shape.width.into(), shape.height.into(), &rgba, hot, 1.0)
}

#[cfg(test)]
pub(crate) mod tests {

    use super::*;
    use crate::stats::Protocol;

    /// A session with no connection behind it, on its own runtime, fed through its sink: a
    /// black `w` × `h` screen.
    pub(crate) fn connected(
        input: InputPolicy,
        (w, h): (u16, u16),
    ) -> (tokio::runtime::Runtime, ConsoleSession, Sink) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let shared = Arc::new(Shared::new(input, Protocol::Vnc, rt.handle().clone()));
        let mut sink = Sink {
            shared: shared.clone(),
        };
        let name = "guest".into();
        sink.event(RfbEvent::Connected {
            width: w,
            height: h,
            name,
        });
        sink.frame(&Framebuffer::new(w, h), &[Rect::new(0, 0, w, h)]);
        let session = ConsoleSession {
            _closer: Arc::new(Closer(shared.clone())),
            shared,
        };
        (rt, session, sink)
    }

    /// A full-input session showing a black 4 × 3 screen and a 1 × 1 white pointer shape.
    fn drawing() -> (tokio::runtime::Runtime, ConsoleMonitor, Sink) {
        let (rt, session, mut sink) = connected(InputPolicy::Full, (4, 3));
        sink.event(RfbEvent::Cursor(Some(Arc::new(CursorShape {
            width: 1,
            height: 1,
            hotspot: (0, 0),
            rgba: vec![255; 4],
        }))));
        (rt, session.monitor(), sink)
    }

    fn move_to(m: &ConsoleMonitor, x: u16, y: u16) {
        m.shared.send(InputEvent::Pointer { x, y, buttons: 0 });
    }

    /// Where a capture shows white pixels.
    fn white(m: &ConsoleMonitor, include_pointer: bool) -> Vec<(u32, u32)> {
        let c = m.capture(include_pointer).unwrap();
        assert_eq!((c.width, c.height), (4, 3));
        let px = c.rgba.as_chunks::<4>().0.iter().enumerate();
        px.filter(|(_, p)| **p == [255; 4])
            .map(|(i, _)| (i as u32 % 4, i as u32 / 4))
            .collect()
    }

    #[test]
    fn captures_draw_the_pointer_where_it_was_sent_and_the_view_does_not() {
        let (_rt, m, mut sink) = drawing();
        assert_eq!(white(&m, true), [], "no position sent yet");
        move_to(&m, 2, 1);
        assert_eq!(white(&m, true), [(2, 1)]);
        assert_eq!(white(&m, false), []);
        let (_, _, live) = m.pixels().to_rgba().unwrap();
        assert!(live.as_chunks::<4>().0.iter().all(|p| *p == [0, 0, 0, 255]));
        // A guest that takes no absolute positions doesn't put its pointer there.
        sink.event(RfbEvent::AbsolutePointer(false));
        assert_eq!(white(&m, true), []);
        sink.event(RfbEvent::AbsolutePointer(true));
        assert_eq!(white(&m, true), [(2, 1)]);
        // Hidden.
        sink.event(RfbEvent::Cursor(None));
        assert_eq!(white(&m, true), []);
    }

    #[test]
    fn the_view_shows_the_guest_pointer_shape_while_it_follows_ours() {
        let (_rt, session, mut sink) = connected(InputPolicy::Full, (4, 3));
        assert_eq!(session.cursor(), None, "none sent yet");
        // Half-transparent red, premultiplied, and a pixel whose color is above its alpha.
        let shape = |rgba: Vec<u8>| {
            let (width, height, hotspot) = (2, 1, (1, 0));
            Arc::new(CursorShape {
                width,
                height,
                hotspot,
                rgba,
            })
        };
        sink.event(RfbEvent::Cursor(Some(shape(vec![
            128, 0, 0, 128, 200, 9, 9, 100,
        ]))));
        let straight = vec![255, 0, 0, 128, 255, 23, 23, 100];
        let expected = CursorImage::rgba(2, 1, &straight, [1, 0], 1.0).map(Cursor::Image);
        assert!(expected.is_some());
        assert_eq!(session.cursor(), expected);
        sink.event(RfbEvent::AbsolutePointer(false));
        assert_eq!(session.cursor(), None, "its pointer isn't under ours");
        sink.event(RfbEvent::AbsolutePointer(true));
        assert_eq!(session.cursor(), expected);
        sink.event(RfbEvent::Cursor(None));
        assert_eq!(session.cursor(), None, "hidden");
    }

    #[test]
    fn a_pointer_move_alone_wakes_captures() {
        let (_rt, m, mut sink) = drawing();
        let mut changes = m.changes();
        changes.mark_unchanged();
        move_to(&m, 1, 1);
        assert!(changes.has_changed().unwrap());
        let seen = *changes.borrow_and_update();
        assert_eq!((seen.frames, seen.done), (1, false), "no new frame");
        move_to(&m, 1, 1);
        assert!(!changes.has_changed().unwrap(), "the same position again");
        // Hiding it changes the drawing; moving it while hidden doesn't.
        sink.event(RfbEvent::Cursor(None));
        assert!(changes.has_changed().unwrap());
        changes.mark_unchanged();
        move_to(&m, 3, 2);
        assert!(!changes.has_changed().unwrap());
        sink.disconnected(&DisconnectReason::Closed);
        assert!(changes.borrow_and_update().done);
    }

    fn clipboard(bytes: &[u8]) -> RfbEvent {
        RfbEvent::Clipboard(baud_rfb::CutText {
            length: bytes.len() as i32,
            bytes: Arc::from(bytes),
        })
    }

    #[test]
    fn only_the_latest_plain_text_is_available_until_disconnect() {
        let (_rt, s, mut sink) = connected(InputPolicy::Full, (4, 3));
        assert_eq!(s.clipboard_activity(), ClipboardActivity::default());
        assert!(!s.send_clipboard("no socket"));
        assert_eq!(s.clipboard_activity().sent, None);
        sink.clipboard_sent();
        assert!(s.clipboard_activity().sent.is_some());
        assert!(s.guest_clipboard().is_none());
        sink.event(clipboard("  café\n".as_bytes()));
        assert_eq!(s.guest_clipboard().unwrap().1.text(), "  café\n");
        sink.event(clipboard(b"caf\xe9"));
        assert_eq!(s.guest_clipboard().unwrap().1.text(), "café");
        sink.event(clipboard(b""));
        assert!(!s.clipboard_activity().available);
        assert!(s.guest_clipboard().is_none());
        sink.event(clipboard(b"new"));
        sink.event(RfbEvent::Clipboard(baud_rfb::CutText {
            length: -4,
            bytes: Arc::from(&b"data"[..]),
        }));
        assert!(s.guest_clipboard().is_none());
        sink.event(clipboard(b"newer"));
        sink.disconnected(&DisconnectReason::Closed);
        assert_eq!(s.clipboard_activity(), ClipboardActivity::default());
        assert!(s.guest_clipboard().is_none());
    }

    #[test]
    fn view_only_sessions_ignore_clipboards() {
        let (_rt, s, mut sink) = connected(InputPolicy::ViewOnly, (4, 3));
        sink.event(clipboard(b"private"));
        assert_eq!(s.clipboard_activity(), ClipboardActivity::default());
        assert!(s.guest_clipboard().is_none());
        assert!(!s.send_clipboard("blocked"));
    }
}
