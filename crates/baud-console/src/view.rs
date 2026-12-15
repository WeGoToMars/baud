//! The console element: the framebuffer scaled to fit, plus pointer and key capture.
//!
//! The frame loop does no I/O and no decoding: the connection's tokio task copies what changed
//! into the session's `Pixels`, and handlers here only queue input onto a channel.

use std::cell::Cell;
use std::rc::Rc;

use baud_core::tuning::WHEEL_NOTCH;
use baud_rfb::{InputEvent, InputPolicy, buttons, key_for_code};
use rune::{
    Color, Drag, El, Mods, Phase, PhysicalInput, PhysicalKeyCode, PointerButton, SurfaceFit,
    SurfacePlace, Tx, WheelEvent, col, el, text,
};

use crate::session::{ConsoleMonitor, ConsoleSession, ConsoleStatus};

/// Builds the console element for one [`ConsoleSession`]. Each key, pointer button and wheel
/// notch pressed in it counts as the owner's ([`ConsoleSession::owner_input`]); a hover doesn't.
///
/// ```no_run
/// # use baud_console::{ConsoleSession, ConsoleView};
/// # use rune::{Cx, El};
/// # struct App { console: ConsoleSession }
/// fn view(s: &App, _: &mut Cx<App>) -> El {
///     ConsoleView::new(&s.console).key("console").build::<App>()
/// }
/// ```
pub struct ConsoleView {
    session: ConsoleSession,
    key: String,
    fit_guest: bool,
    all_keys: bool,
    locked: bool,
    window_keys: Option<WindowKeys>,
}

/// Whether the window acts on a key, held with these modifiers.
pub type WindowKeys = fn(PhysicalKeyCode, Mods) -> bool;

impl ConsoleView {
    pub fn new(session: &ConsoleSession) -> ConsoleView {
        ConsoleView {
            session: session.clone(),
            key: "console".into(),
            fit_guest: false,
            all_keys: false,
            locked: false,
            window_keys: None,
        }
    }

    /// The element key (scope it if the app shows several consoles).
    pub fn key(mut self, key: impl Into<String>) -> ConsoleView {
        self.key = key.into();
        self
    }

    /// Keep the guest's resolution matched to this element's size, one guest pixel per point
    /// ([`ConsoleSession::fit_guest`]). Off by default; turning it off leaves the guest as it is.
    /// Needs [`InputPolicy::Full`].
    pub fn fit_guest(mut self, on: bool) -> ConsoleView {
        self.fit_guest = on;
        self
    }

    /// Send the guest every key the window gets, even one the window or a menu would act on if
    /// nobody took it (⌘W, ⌘M, Alt+F4, Alt+Space's window menu). Off by default: those keys stay
    /// with the window, as everywhere on the desktop.
    pub fn all_keys(mut self, on: bool) -> ConsoleView {
        self.all_keys = on;
        self
    }

    /// Whether the window holds the pointer locked ([`rune::Cx::pointer_locked`]). A guest that
    /// takes only relative motion gets buttons and the wheel only while it does.
    pub fn pointer_locked(mut self, on: bool) -> ConsoleView {
        self.locked = on;
        self
    }

    /// The app's keys, such as switching tabs, that stay with the window as its own shortcuts
    /// do, unless [`Self::all_keys`] is on.
    pub fn window_keys(mut self, keys: WindowKeys) -> ConsoleView {
        self.window_keys = Some(keys);
        self
    }

    /// The element. `S` is the app's state type (Rune routes physical keys through it).
    pub fn build<S: 'static>(self) -> El {
        let s = self.session;
        let key = self.key.clone();
        let (mut e, live) = screen(self.key, &s.status(), s.frames(), s.pixels());
        if s.input_policy() == InputPolicy::ViewOnly {
            return e;
        }
        // Keys only reach the guest while the screen has focus, and a key with nowhere to go is
        // dropped. Keep the screen focusable even while "Connecting…" so it takes focus on mount
        // immediately instead of letting a toolbar button steal focus before the first frame.
        e = e
            .focusable(true)
            .on_mount(move |_: &mut S, tx: &mut Tx| tx.focus_when_shown(key.clone(), false));
        s.fit_guest(self.fit_guest);
        // Also while "Connecting…": same element, same size, so the first request can go out as
        // soon as the server allows it.
        let fit = s.clone();
        let element = Rc::new(Cell::new([0.0f32; 2]));
        let size = element.clone();
        e = e.on_layout_any(move |[_, _, w, h], tx: &mut Tx| {
            fit.set_view_size(w, h);
            size.set([w, h]);
            tx.live_only();
        });
        if !live {
            return e;
        }

        // A guest without an absolute pointer (VMware without its mouse driver) follows only
        // relative motion: a click captures the pointer, Escape lets it go. Buttons and the
        // wheel reach it only while captured, as its pointer isn't under ours; the capturing
        // click itself doesn't.
        let relative = s.absolute_pointer() == Some(false);
        let captured = relative && self.locked;
        if relative {
            let (motion, element) = (s.clone(), element.clone());
            e = e.pointer_lock(move |_: &mut S, [dx, dy], tx: &mut Tx| {
                let per_point = guest_per_point(motion.size(), element.get(), tx.scale());
                let mut rest = motion.motion_rest();
                let [x, y] = [rest[0] + dx * per_point, rest[1] + dy * per_point];
                let whole = |v: f32| v.trunc().clamp(i16::MIN.into(), i16::MAX.into());
                *rest = [x - whole(x), y - whole(y)];
                drop(rest);
                motion.input(InputEvent::Motion {
                    dx: whole(x) as i16,
                    dy: whole(y) as i16,
                });
                tx.live_only();
            });
        }

        // The guest's own pointer shape, where it follows ours.
        if let Some(cursor) = s.cursor().filter(|_| !relative) {
            e = e.cursor(cursor);
        }

        let hover = s.clone();
        e = e.on_pointer_move_any(move |p, tx| {
            let point = guest_point(hover.size(), [p.x, p.y], [p.w, p.h], tx.scale(), false);
            if let Some((x, y)) = point {
                let (_, held) = hover.pointer();
                hover.input(InputEvent::Pointer {
                    x,
                    y,
                    buttons: held,
                });
            }
            tx.live_only();
        });

        let drag = s.clone();
        e = e
            .pointer_buttons([PointerButton::Secondary, PointerButton::Middle])
            .on_drag_any(move |d: &mut Drag, tx: &mut Tx| {
                // A release always goes, so no button stays held in the guest.
                if relative && !captured && d.phase != Phase::Up {
                    tx.live_only();
                    return;
                }
                let bit = match tx.button() {
                    PointerButton::Primary => buttons::LEFT,
                    PointerButton::Secondary => buttons::RIGHT,
                    PointerButton::Middle => buttons::MIDDLE,
                    _ => 0,
                };
                let (_, held) = drag.pointer();
                let held = match d.phase {
                    Phase::Down => {
                        drag.note_owner_input();
                        held | bit
                    }
                    Phase::Move => held | bit,
                    Phase::Up => held & !bit,
                };
                let point = guest_point(drag.size(), [d.x, d.y], [d.w, d.h], tx.scale(), true);
                if let Some((x, y)) = point {
                    drag.input(InputEvent::Pointer {
                        x,
                        y,
                        buttons: held,
                    });
                }
                tx.live_only();
            });

        let wheel = s.clone();
        let travel = Rc::new(Cell::new((0.0f32, 0.0f32)));
        e = e.on_wheel_any(move |w: WheelEvent, tx: &mut Tx| {
            if relative && !captured {
                return false;
            }
            // Over the letterbox, where the pointer last was over the screen.
            let at = guest_point(wheel.size(), [w.x, w.y], element.get(), tx.scale(), false);
            let Some((x, y)) = at.or(wheel.pointer().0) else {
                return false;
            };
            // Vertical is the delta before Rune turns Shift+wheel horizontal: the guest has
            // Shift held already and turns it itself. A mouse wheel counts in notches.
            let (v, h) = travel.get();
            let mut axes = [
                (
                    v + w
                        .ticks
                        .unwrap_or_else(|| w.unrouted_dy.unwrap_or(w.dy) / WHEEL_NOTCH),
                    buttons::WHEEL_UP,
                    buttons::WHEEL_DOWN,
                ),
                (
                    h + w.ticks_x.unwrap_or_else(|| match w.unrouted_dy {
                        Some(_) => 0.0,
                        None => w.dx / WHEEL_NOTCH,
                    }),
                    buttons::WHEEL_LEFT,
                    buttons::WHEEL_RIGHT,
                ),
            ];
            let (_, held) = wheel.pointer();
            for (n, positive, negative) in &mut axes {
                while n.abs() >= 1.0 {
                    let b = if *n > 0.0 { *positive } else { *negative };
                    *n -= 1.0f32.copysign(*n);
                    wheel.note_owner_input();
                    wheel.input(InputEvent::Pointer {
                        x,
                        y,
                        buttons: held | b,
                    });
                    wheel.input(InputEvent::Pointer {
                        x,
                        y,
                        buttons: held,
                    });
                }
            }
            travel.set((axes[0].0, axes[1].0));
            tx.live_only();
            true
        });

        let (keys, all) = (s.clone(), self.all_keys);
        let window = self.window_keys.filter(|_| !all);
        e.on_physical_input(move |_: &mut S, ev: &PhysicalInput, tx| {
            physical(&keys, all, window, ev, tx)
        })
    }
}

/// A session's screen that can't send input: the guest's screen scaled to fit, with no
/// pointer, wheel or key handlers. Built from a [`ConsoleMonitor`], which has no way to send.
///
/// ```no_run
/// # use baud_console::{ConsoleSession, MonitorView};
/// # fn demo(session: &ConsoleSession) {
/// MonitorView::new(&session.monitor()).key("pip").build()
/// # ;
/// # }
/// ```
pub struct MonitorView {
    monitor: ConsoleMonitor,
    key: String,
}

impl MonitorView {
    pub fn new(monitor: &ConsoleMonitor) -> MonitorView {
        MonitorView {
            monitor: monitor.clone(),
            key: "console".into(),
        }
    }

    pub fn key(mut self, key: impl Into<String>) -> MonitorView {
        self.key = key.into();
        self
    }

    pub fn build(self) -> El {
        let m = self.monitor;
        screen(self.key, &m.status(), m.frames(), m.pixels()).0
    }
}

/// The framebuffer scaled to fit (`true`), or a line saying why there's nothing to show yet.
fn screen(key: String, status: &ConsoleStatus, frames: u64, pixels: &rune::Pixels) -> (El, bool) {
    let msg = match status {
        ConsoleStatus::Connected { .. } if frames > 0 => {
            let e = el()
                .key(key)
                .w_full()
                .h_full()
                .min_h(0.0)
                .fill(Color::BLACK)
                .pixels_fit(pixels, SurfaceFit::Fit);
            return (e, true);
        }
        ConsoleStatus::Connected { .. } | ConsoleStatus::Connecting => "Connecting…".to_string(),
        ConsoleStatus::Disconnected(r) => format!("Console disconnected\n{r}"),
    };
    let e = col()
        .key(key)
        .w_full()
        .h_full()
        .min_h(0.0)
        .center()
        .justify_center()
        .fill(Color::BLACK)
        .child(text(msg).color(Color::WHITE.alpha(0.7)));
    (e, false)
}

/// Forwards a physical key; returns whether the console took it. Attached only with full input.
/// Unless `all`, a key the window or a menu would act on if nobody took it stays with them, as
/// everywhere on the desktop: ⌘W and ⌘M on a Mac (or what System Settings maps Close and
/// Minimize to), Alt+F4 on Windows, and Alt+Space's window menu on Windows and Linux.
fn physical(
    s: &ConsoleSession,
    all: bool,
    window: Option<WindowKeys>,
    ev: &PhysicalInput,
    tx: &Tx,
) -> bool {
    match ev {
        // The window's menu, or the window going away, takes the keyboard, so the releases of
        // keys held with this one (Alt of Alt+Space) may never come back here: the guest lets
        // go of them now instead of keeping them stuck down.
        PhysicalInput::Key { .. } if !all && tx.key_fallback().is_some() => {
            s.input(InputEvent::ReleaseKeys);
            false
        }
        PhysicalInput::Key { key, mods, .. } if window.is_some_and(|w| w(*key, *mods)) => false,
        PhysicalInput::Key { key, pressed, .. } => {
            match rune::dom_code(*key).and_then(key_for_code) {
                Some(k) => {
                    if *pressed {
                        s.note_owner_input();
                    }
                    s.input(InputEvent::Key(k.input(*pressed)));
                    true
                }
                None => false,
            }
        }
        PhysicalInput::FocusLost => {
            s.input(InputEvent::ReleaseKeys);
            false
        }
        PhysicalInput::Modifiers(_) => false,
    }
}

/// The guest pixel under `point` in an element `element` points big, where `El::pixels_fit`
/// letterboxes a guest screen of `size` at `scale` device pixels per point. A point in the
/// letterbox gives `None` unless `clamp` (a drag that wanders off keeps tracking the edge).
fn guest_point(
    size: Option<(u16, u16)>,
    point: [f32; 2],
    element: [f32; 2],
    scale: f32,
    clamp: bool,
) -> Option<(u16, u16)> {
    let (w, h) = size?;
    let (fit, place, image) = (SurfaceFit::Fit, SurfacePlace::CENTRED, (w.into(), h.into()));
    let [x, y] = if clamp {
        fit.source_point_clamped_scaled(place, element, image, point, scale)
    } else {
        fit.source_point_scaled(place, element, image, point, scale)
    }?;
    // The right and bottom edges come back as `w` and `h`: they're in the last pixel.
    let px = |v: f32, n: u16| (v as u16).min(n - 1);
    Some((px(x, w), px(y, h)))
}

/// Guest pixels per point of the view, where `El::pixels_fit` letterboxes a guest screen of
/// `size` in an element `element` points big at `scale` device pixels per point. 1 before the
/// first layout.
fn guest_per_point(size: Option<(u16, u16)>, element: [f32; 2], scale: f32) -> f32 {
    let Some((w, h)) = size else { return 1.0 };
    let image = (w.into(), h.into());
    match SurfaceFit::Fit.placement_scaled(SurfacePlace::CENTRED, element, image, scale) {
        Some(([_, _, drawn, _], _)) if drawn > 0.0 => f32::from(w) / drawn,
        _ => 1.0,
    }
}

#[cfg(test)]
mod tests {
    use baud_core::tuning::WHEEL_NOTCH;
    use std::sync::Arc;

    use baud_rfb::{CursorShape, FrameSink, InputPolicy, RfbEvent};
    use rune::{Cursor, Cx, Env, Key, KeyEvent, Runtime, WheelEvent};

    use super::{ConsoleView, guest_per_point, guest_point};
    use crate::ConsoleSession;
    use crate::session::Sink;
    use crate::session::tests::connected;

    /// A session showing a black `w` × `h` screen in a 64 × 40 pt view at 1x, which locks the
    /// pointer as Rune says. `relative` guests take only relative motion.
    fn shown(
        (w, h): (u16, u16),
        relative: bool,
    ) -> (
        tokio::runtime::Runtime,
        ConsoleSession,
        Sink,
        Runtime<ConsoleSession>,
    ) {
        let (tokio, session, mut sink) = connected(InputPolicy::Full, (w, h));
        sink.event(RfbEvent::AbsolutePointer(!relative));
        let view = |s: &ConsoleSession, cx: &mut Cx<ConsoleSession>| {
            let locked = cx.pointer_locked();
            ConsoleView::new(s)
                .pointer_locked(locked)
                .build::<ConsoleSession>()
        };
        let mut rt = Runtime::new(session.clone(), view, (64.0, 40.0), Env::new(true, 1.0));
        rt.frame(0.0);
        (tokio, session, sink, rt)
    }

    /// A guest that takes only relative motion gets the wheel only while the pointer is
    /// locked: not before the click that locks it, and not once Escape lets it go.
    #[test]
    fn a_relative_guest_gets_the_wheel_only_while_the_pointer_is_locked() {
        let (_tokio, session, _sink, mut rt) = shown((64, 40), true);
        // A second apart, each notch is a wheel run of its own: Rune keeps a run with whoever
        // took its first notch. `Runtime::wheel` would only scroll scroll views.
        let notch = |rt: &mut Runtime<ConsoleSession>| {
            rt.wheel_event(WheelEvent::new(0.0, WHEEL_NOTCH).at(32.0, 20.0));
            rt.frame(1.0);
        };
        notch(&mut rt);
        assert_eq!(session.owner_input(), 0, "not locked yet");
        rt.pointer_down(32.0, 20.0);
        rt.pointer_up(32.0, 20.0);
        rt.frame(0.0);
        assert!(rt.pointer_locked());
        assert_eq!(
            session.owner_input(),
            0,
            "the click that locks it stays here"
        );
        notch(&mut rt);
        assert_eq!(session.owner_input(), 1);
        rt.key(KeyEvent::from(Key::Escape));
        rt.frame(0.0);
        assert!(!rt.pointer_locked());
        notch(&mut rt);
        assert_eq!(session.owner_input(), 1, "let go");
    }

    /// The wheel scrolls the guest where it is over the screen, and a tilt wheel's horizontal
    /// notches count as notches, whatever distance the system scrolls them by.
    #[test]
    fn the_wheel_scrolls_where_it_is_by_whole_notches() {
        // 128 × 80 in 64 × 40 pt: two guest pixels a point.
        let (_tokio, session, _sink, mut rt) = shown((128, 80), false);
        rt.wheel_event(WheelEvent::new(0.0, WHEEL_NOTCH).at(48.0, 30.0));
        rt.frame(0.0);
        assert_eq!(session.pointer().0, Some((96, 60)));
        assert_eq!(session.owner_input(), 1);
        let tilt = WheelEvent::new(3.0 * WHEEL_NOTCH, 0.0).at(16.0, 10.0);
        rt.wheel_event(tilt.ticks_x(Some(1.0)));
        rt.frame(0.0);
        assert_eq!(session.pointer().0, Some((32, 20)));
        assert_eq!(session.owner_input(), 2, "one notch");
    }

    /// Over the screen the host's pointer takes the guest's pointer shape once the guest sends
    /// one, and goes back to the arrow while the guest hides it.
    #[test]
    fn the_pointer_takes_the_guest_pointer_shape() {
        let (_tokio, session, mut sink, mut rt) = shown((64, 40), false);
        let shape = CursorShape {
            width: 1,
            height: 1,
            hotspot: (0, 0),
            rgba: vec![255; 4],
        };
        // `invalidate` stands in for the app's rebuild on `ConsoleSession::on_change`.
        sink.event(RfbEvent::Cursor(Some(Arc::new(shape))));
        let guest = session.cursor().expect("the guest's shape");
        rt.invalidate();
        rt.pointer_move(32.0, 20.0);
        rt.frame(0.0);
        assert_eq!(rt.cursor(), guest);
        sink.event(RfbEvent::Cursor(None));
        rt.invalidate();
        rt.pointer_move(33.0, 20.0);
        rt.frame(0.0);
        assert_eq!(rt.cursor(), Cursor::Default);
    }

    #[test]
    fn letterboxed_mapping() {
        // 1280x800 in a 640x600 element: image 640x400, 100 pt bars top and bottom; the same
        // in points on a 2x display.
        let at = |x, y, scale, clamp| {
            guest_point(Some((1280, 800)), [x, y], [640.0, 600.0], scale, clamp)
        };
        for scale in [1.0, 2.0] {
            assert_eq!(at(0.0, 100.0, scale, false), Some((0, 0)));
            assert_eq!(at(320.0, 300.0, scale, false), Some((640, 400)));
            assert_eq!(at(639.9, 499.9, scale, false), Some((1279, 799)));
            assert_eq!(
                at(640.0, 500.0, scale, false),
                Some((1279, 799)),
                "the far edge"
            );
            assert_eq!(at(320.0, 50.0, scale, false), None, "top bar");
            assert_eq!(at(320.0, 50.0, scale, true), Some((640, 0)));
            // Relative motion moves as far on the guest's screen as it does in the view.
            let per = guest_per_point(Some((1280, 800)), [640.0, 600.0], scale);
            assert!((per - 2.0).abs() < 1e-3, "{per}");
        }
    }

    /// At 125%, a 480 × 322 pt view of 1920 × 1080 paints rows from y = 26.4 to 296.8 pt: the
    /// centers of its first and last device rows and columns map inside the image, and points
    /// just past them don't.
    #[test]
    fn fractional_scale_mapping_matches_the_painted_image() {
        let at = |x, y| guest_point(Some((1920, 1080)), [x, y], [480.0, 322.0], 1.25, false);
        assert!(at(240.0, 26.8).is_some_and(|(_, y)| y <= 1), "first row");
        assert!(at(240.0, 296.4).is_some_and(|(_, y)| y >= 1078), "last row");
        assert_eq!(at(240.0, 26.0), None);
        assert_eq!(at(240.0, 297.0), None);
        assert!(at(0.4, 160.0).is_some_and(|(x, _)| x <= 1), "first column");
        let last = at(479.6, 160.0);
        assert!(last.is_some_and(|(x, _)| x >= 1918), "last column");
        let per = guest_per_point(Some((1920, 1080)), [480.0, 322.0], 1.25);
        assert!((per - 4.0).abs() < 1e-3, "{per}");
    }
}
